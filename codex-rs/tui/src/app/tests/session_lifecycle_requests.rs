#[path = "archived_thread_tests.rs"]
mod archived_thread_tests;
#[path = "cloud_rows_tests.rs"]
mod cloud_rows;
#[path = "dynamic_tool_test_support.rs"]
mod dynamic_tool_test_support;

use super::realtime_requests::test_agent_message;
use super::realtime_requests::test_user_message;
use super::*;
use crate::app::session_lifecycle::FreshSessionStart;
use crate::app_event::TranscriptExportDestination;
use crate::bottom_pane::BottomPaneView;
use crate::statusline_metrics::tests::Collector;
use crate::test_support::boxed_future;
use app_test_support::create_fake_paginated_rollout;
use app_test_support::create_fake_parented_rollout_with_source;
use app_test_support::create_fake_rollout;
use app_test_support::rollout_path;
use codex_app_server_client::AppServerEvent;
use codex_app_server_protocol::ClientNotification;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::JSONRPCError;
use codex_app_server_protocol::JSONRPCErrorError;
use codex_app_server_protocol::JSONRPCMessage;
use codex_app_server_protocol::JSONRPCRequest;
use codex_app_server_protocol::JSONRPCResponse;
use codex_app_server_protocol::SortDirection;
use codex_app_server_protocol::ThreadHistoryMode;
use codex_app_server_protocol::ThreadItemsListCursor;
use codex_app_server_protocol::ThreadItemsListParams;
use codex_app_server_protocol::ThreadItemsListResponse;
use codex_app_server_protocol::ThreadStatus;
use codex_context_fragments::side_conversation_boundary;
use codex_protocol::AgentPath;
use codex_protocol::items::AgentMessageContent;
use codex_protocol::items::AgentMessageItem;
use codex_protocol::items::EnteredReviewModeItem;
use codex_protocol::items::ExitedReviewModeItem;
use codex_protocol::items::TurnItem;
use codex_protocol::items::UserMessageItem;
use codex_protocol::protocol::ItemCompletedEvent;
use codex_protocol::protocol::ReviewTarget;
use codex_protocol::user_input::UserInput as CoreUserInput;
use codex_state::SqliteConfig;
use futures::SinkExt;
use futures::StreamExt;
use pretty_assertions::assert_eq;
use std::sync::Mutex;
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio_tungstenite::accept_async;
use tokio_tungstenite::tungstenite::Error as WebSocketError;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::error::ProtocolError;

#[tokio::test]
async fn diff_result_matches_the_server_session_thread_and_cwd() -> Result<()> {
    use codex_utils_path_uri::LegacyAppPathString;
    use codex_utils_path_uri::PathUri;

    let mut app = make_test_app().await;
    let (client, _commands, _events) =
        codex_app_server_client::CloudClient::channel(/*capacity*/ 1);
    let mut server = AppServerSession::new(
        crate::backend_id::BackendId::new(),
        codex_app_server_client::AppServerClient::Cloud(client),
        crate::ThreadParamsMode::Cloud,
    );
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let foreign_cwd = if cfg!(windows) { "/repo" } else { r"D:\repo" };
    let cwd = PathUri::try_from(LegacyAppPathString::from_string(foreign_cwd))?;
    let mut session = test_thread_session(ThreadId::new(), app.config.cwd.to_path_buf());
    session.cwd = cwd.clone();
    let thread_id = Some(session.thread_id);
    app.configure_test_session(session);
    for (thread_id, cwd) in [
        (thread_id, app.config.cwd.clone().into()),
        (Some(ThreadId::new()), cwd.clone()),
    ] {
        let stale = AppEvent::DiffResult {
            thread_id,
            cwd,
            text: "old diff".into(),
        };
        Box::pin(app.handle_event(&mut tui, &mut server, stale)).await?;
        assert!(app.overlay.is_none());
    }

    let current = AppEvent::DiffResult {
        thread_id,
        cwd,
        text: "current diff".into(),
    };
    Box::pin(app.handle_event(&mut tui, &mut server, current)).await?;
    assert!(app.overlay.is_some());
    Ok(())
}

#[tokio::test]
async fn late_startup_skills_do_not_overwrite_a_notification_refresh() -> Result<()> {
    let (mut app, _events, mut ops) = make_test_app_with_channels().await;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let mut server = start_config_write_test_app_server(&app).await?;
    let cwd = app.config.codex_home.to_path_buf();
    app.enqueue_primary_thread_session(test_thread_session(ThreadId::new(), cwd), Vec::new())
        .await?;
    while ops.try_recv().is_ok() {}
    let startup = AppEvent::SkillsListLoaded {
        cwd: app.chat_widget.session_cwd().clone(),
        result: Ok(SkillsListResponse { data: vec![] }),
    };

    app.chat_widget.insert_str("$skill-creator");
    app.chat_widget.handle_server_notification(
        ServerNotification::SkillsChanged(codex_app_server_protocol::SkillsChangedNotification {}),
        /*replay_kind*/ None,
    );
    app.submit_active_thread_op(&mut server, ops.try_recv()?)
        .await?;
    let refreshed = render_bottom_popup(&app.chat_widget, /*width*/ 80);
    let row = refreshed
        .lines()
        .find(|line| line.contains("[Skill]"))
        .expect("refresh opens the skill picker");
    insta::assert_snapshot!(row, @"› Skill Creator  [Skill] Create or update a skill");

    app.handle_event(&mut tui, &mut server, startup).await?;
    assert_eq!(
        render_bottom_popup(&app.chat_widget, /*width*/ 80),
        refreshed
    );
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn cloud_refreshes_account_skills_without_a_skills_list_rpc() -> Result<()> {
    use futures::FutureExt;

    let (mut app, mut events, mut ops) = make_test_app_with_channels().await;
    let id = ThreadId::new();
    let cwd = app.config.cwd.to_path_buf();
    app.enqueue_primary_thread_session(test_thread_session(id, cwd.clone()), Vec::new())
        .await?;
    let refresh = std::iter::from_fn(|| ops.try_recv().ok())
        .find(|op| matches!(op, Op::ListSkills { .. }))
        .expect("session configuration queues a skills refresh");

    let (client, mut commands, _events) =
        codex_app_server_client::CloudClient::channel(/*capacity*/ 1);
    let mut server = AppServerSession::new(
        crate::backend_id::BackendId::new(),
        codex_app_server_client::AppServerClient::Cloud(client),
        crate::ThreadParamsMode::Cloud,
    );
    let mut tui = crate::tui::test_support::make_test_tui()?;
    app.backend_registry.connect(&server);
    while events.try_recv().is_ok() {}
    for event in [
        AppEvent::CodexOp(refresh),
        AppEvent::SkillsListLoaded {
            cwd: app.config.cwd.clone().into(),
            result: Err("stale local skills refresh".into()),
        },
    ] {
        Box::pin(app.handle_event(&mut tui, &mut server, event))
            .now_or_never()
            .expect("Cloud should not wait for a skills response")?;
    }
    let result = events
        .recv()
        .await
        .expect("background account skill result");
    let AppEvent::CloudAccountSkillsLoaded {
        backend,
        request_id,
        ..
    } = &result
    else {
        panic!("expected a Cloud account skill result");
    };
    let backend = *backend;
    let request_id = *request_id;
    assert_eq!(backend, server.backend_id());
    app.handle_event(&mut tui, &mut server, AppEvent::RefreshCloudSkillPicker)
        .await?;
    assert_eq!(app.backend_registry.skill_lookup(backend), Some(request_id));
    app.handle_event(
        &mut tui,
        &mut server,
        AppEvent::CloudAccountSkillsLoaded {
            backend,
            request_id: uuid::Uuid::new_v4(),
            result: Ok(Default::default()),
        },
    )
    .await?;
    assert_eq!(app.backend_registry.skill_lookup(backend), Some(request_id));

    app.handle_event(&mut tui, &mut server, result).await?;
    // A confirmed empty inventory also survives a new thread. Opening the picker still checks.
    app.preload_cloud_account_skills(&server);
    assert_eq!(app.backend_registry.skill_lookup(backend), None);
    app.handle_event(&mut tui, &mut server, AppEvent::RefreshCloudSkillPicker)
        .await?;
    assert!(app.backend_registry.skill_lookup(backend).is_some());
    assert!(commands.try_recv().is_err());
    Ok(())
}

#[tokio::test]
async fn cloud_enter_recovers_drafts_from_server_receipts() -> Result<()> {
    use codex_app_server_client::CloudOperation;
    use codex_app_server_client::CloudUserMessageReceipt::Duplicate;
    use codex_app_server_client::CloudUserMessageReceipt::Started;
    use codex_app_server_client::CloudUserMessageReceipt::Steered;

    let turn = test_turn("actual", TurnStatus::InProgress, Vec::new());
    let mut rendered_receipts = Vec::new();
    for (label, receipt) in [
        ("Started", Some(Ok(Started(turn.clone())))),
        ("Steered", Some(Ok(Steered(turn.clone())))),
        ("Unconfirmed", None),
        (
            "Rejected",
            Some(Err(JSONRPCErrorError {
                code: -32602,
                message: "reply stream closed before submission".into(),
                data: None,
            })),
        ),
        ("Duplicate", Some(Ok(Duplicate { turn_id: None }))),
    ] {
        let (mut app, mut events, mut ops) = make_test_app_with_channels().await;
        let id = ThreadId::new();
        app.enqueue_primary_thread_session(
            test_thread_session(id, app.config.cwd.to_path_buf()),
            Vec::new(),
        )
        .await?;
        app.ensure_thread_channel(id)
            .store
            .lock()
            .await
            .set_active_turn_id("stale".into());
        app.chat_widget.handle_server_notification(
            turn_started_notification(id, "stale"),
            /*replay_kind*/ None,
        );
        while events.try_recv().is_ok() {}
        app.chat_widget.apply_external_edit("follow up".into());
        app.chat_widget
            .handle_key_event(KeyEvent::from(KeyCode::Enter));
        let op = next_user_turn_op(&mut ops);
        let Op::UserTurn {
            client_user_message_id,
            items,
            ..
        } = &op
        else {
            unreachable!()
        };
        let expected = (Some(client_user_message_id.clone()), items.clone());

        let (client, mut commands, _events) =
            codex_app_server_client::CloudClient::channel(/*capacity*/ 1);
        let mut server = AppServerSession::new(
            crate::backend_id::BackendId::new(),
            codex_app_server_client::AppServerClient::Cloud(client),
            crate::ThreadParamsMode::Cloud,
        );
        let rejected = matches!(receipt, Some(Err(_)));
        let admitted = matches!(receipt, Some(Ok(Started(_) | Steered(_))));
        let steered = matches!(receipt, Some(Ok(Steered(_))));
        let (result, ()) = tokio::join!(app.submit_thread_op(&mut server, id, op), async {
            let command = commands.recv().await.unwrap();
            let CloudOperation::SubmitUserMessage(params) = command.operation else {
                panic!("Enter must start or steer")
            };
            assert_eq!(params.thread_id, id.to_string());
            assert_eq!((params.client_user_message_id, params.input), expected);
            if let Some(receipt) = receipt {
                command
                    .response
                    .send(Ok(receipt.map(|r| serde_json::to_value(r).unwrap())))
                    .unwrap();
            }
        });
        result?;
        if !rejected {
            app.chat_widget.handle_server_notification(
                turn_completed_notification(id, "stale", TurnStatus::Interrupted),
                /*replay_kind*/ None,
            );
            assert_eq!(app.chat_widget.composer_text_with_pending(), "");
        }
        if admitted {
            app.chat_widget.handle_server_notification(
                turn_started_notification(id, "actual"),
                /*replay_kind*/ None,
            );
        }
        if steered {
            app.chat_widget.handle_server_notification(
                turn_completed_notification(id, "actual", TurnStatus::Interrupted),
                /*replay_kind*/ None,
            );
        }
        let history = std::iter::from_fn(|| events.try_recv().ok())
            .filter_map(|event| match event {
                AppEvent::InsertHistoryCell(cell) => {
                    Some(lines_to_single_string(&cell.display_lines(/*width*/ 80)))
                }
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        let composer =
            normalize_snapshot_paths(render_bottom_popup(&app.chat_widget, /*width*/ 80));
        rendered_receipts.push(format!("── {label} ──\n{history}\n{composer}"));
        assert!(
            !std::iter::from_fn(|| ops.try_recv().ok()).any(|op| matches!(op, Op::UserTurn { .. }))
        );
    }
    insta::assert_snapshot!("cloud_composer_receipts", rendered_receipts.join("\n\n"));
    Ok(())
}

async fn drive_automatic_recovery<F: std::future::Future>(
    future: F,
    commands: &mut tokio::sync::mpsc::Receiver<codex_app_server_client::CloudCommand>,
) -> F::Output {
    tokio::pin!(future);
    loop {
        tokio::select! {
            value = &mut future => return value,
            Some(command) = commands.recv() => {
                if matches!(command.operation, codex_app_server_client::CloudOperation::UnsubscribeIfIdle { .. }) {
                    command.response.send(Ok(Ok(serde_json::Value::Null))).unwrap();
                    continue;
                }
                let codex_app_server_client::CloudOperation::Request(request) = command.operation else {
                    panic!("unexpected submission during automatic recovery");
                };
                let value = match *request {
                    ClientRequest::ThreadLoadedList { .. } => serde_json::json!({"data":[],"nextCursor":null}),
                    ClientRequest::ThreadGoalGet { .. } => serde_json::json!({"goal":null}),
                    ClientRequest::ThreadUnsubscribe { .. } => serde_json::json!({"status":"unsubscribed"}),
                    _ => panic!("unexpected request during automatic recovery"),
                };
                command.response.send(Ok(Ok(value))).unwrap();
            }
        }
    }
}

async fn disconnect_cloud_stream(app: &mut App, server: &AppServerSession, id: ThreadId) {
    let loss = serde_json::from_value(serde_json::json!({
        "threadId": id.to_string(), "turnId": "", "willRetry": true,
        "error": { "message": "Cloud reply stream disconnected." }
    }))
    .unwrap();
    let loss = AppServerEvent::ThreadStreamDisconnected(Box::new(loss));
    app.handle_app_server_event(server, loss).await;
    assert!(app.reconnect.cloud_resume.is_some());
}

fn completed_item(id: ThreadId, turn: &str, item: ThreadItemPayload) -> ServerNotification {
    use codex_app_server_protocol::ItemCompletedNotification;
    ServerNotification::ItemCompleted(ItemCompletedNotification::new(
        id.to_string(),
        turn.into(),
        item,
        /*started_at_ms*/ None,
        /*completed_at_ms*/ 1,
    ))
}

fn is_user_turn(event: &AppEvent) -> bool {
    let (AppEvent::SubmitThreadOp { op, .. } | AppEvent::CodexOp(op)) = event else {
        return false;
    };
    matches!(op, Op::UserTurn { .. })
}

#[tokio::test]
async fn failed_cloud_interrupt_can_be_retried_on_the_same_turn() -> Result<()> {
    let mut app = make_test_app().await;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let id = ThreadId::new();
    app.enqueue_primary_thread_session(
        test_thread_session(id, app.config.cwd.to_path_buf()),
        vec![test_turn("running", TurnStatus::InProgress, vec![])],
    )
    .await?;
    let (client, mut commands, _events) =
        codex_app_server_client::CloudClient::channel(/*capacity*/ 1);
    let mut server = AppServerSession::new(
        crate::backend_id::BackendId::new(),
        codex_app_server_client::AppServerClient::Cloud(client),
        crate::ThreadParamsMode::Cloud,
    );
    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    app.app_event_tx = AppEventSender::new(tx);
    for retry in [false, true] {
        app.try_submit_active_thread_op_via_app_server(&mut server, id, &AppCommand::Interrupt)
            .await?;
        let command = tokio::time::timeout(Duration::from_secs(/*secs*/ 1), commands.recv())
            .await?
            .unwrap();
        assert!(
            matches!(command.operation, codex_app_server_client::CloudOperation::Request(request)
            if matches!(request.as_ref(), ClientRequest::TurnInterrupt { params, .. } if params.turn_id == "running"))
        );
        if retry {
            command
                .response
                .send(Ok(Ok(serde_json::json!({}))))
                .unwrap();
        } else {
            drop(command.response);
            let event = tokio::time::timeout(Duration::from_secs(/*secs*/ 1), events.recv())
                .await?
                .unwrap();
            Box::pin(app.handle_event(&mut tui, &mut server, event)).await?;
            assert_matches!(
                app.pop_active_thread_event(),
                Some(ThreadBufferedEvent::InterruptFailure(_))
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn passive_native_correction_preserves_rendered_markdown() -> Result<()> {
    for (before, continuation, after, skip_rows) in [
        ("An answer", None, "An answer\n\n**More detail**", Some(1)),
        ("An answer", None, "An answer with **more detail**", Some(0)),
        ("Foo", Some(("bar", true)), "Foobar\n\nMore", Some(0)),
        (
            "An answer",
            Some(("\n\n**More detail**", /*printed*/ true)),
            "An answer\n\n**More detail**\n\nOne last point",
            Some(3),
        ),
        (
            "An answer",
            Some(("\n\n**More detail**", /*printed*/ false)),
            "An answer\n\n**More detail**\n\nOne last point",
            Some(1),
        ),
        ("An answer", None, "An answer\n\nMore detail", None),
    ] {
        let mut app = make_test_app().await;
        let (client, _commands, _events) =
            codex_app_server_client::CloudClient::channel(/*capacity*/ 1);
        let mut server = AppServerSession::new(
            crate::backend_id::BackendId::new(),
            codex_app_server_client::AppServerClient::Cloud(client),
            crate::ThreadParamsMode::Cloud,
        );
        let mut tui = crate::tui::test_support::make_test_tui()?;
        let item = ("turn".to_owned(), "reply".to_owned());
        let mut old = crate::history_cell::AgentMarkdownCell::new(
            before.to_owned(),
            app.config.cwd.as_path(),
        );
        old.interrupted_item = Some(item.clone());
        app.insert_history_cell(&mut tui, Box::new(old));
        if let Some((continuation, printed)) = continuation {
            let mut fragment = crate::history_cell::AgentMarkdownCell::new(
                continuation.trim().to_owned(),
                app.config.cwd.as_path(),
            )
            .with_copy_source(Some(continuation.to_owned()));
            fragment.interrupted_item = Some(item.clone());
            if printed {
                app.insert_history_cell(&mut tui, Box::new(fragment));
            } else {
                let fragment: Arc<dyn HistoryCell> = Arc::new(fragment);
                app.native_history.defer(&fragment);
                app.transcript_cells.push(fragment);
            }
            assert_eq!(
                tui.pending_history_lines_for_test().iter().any(|line| line
                    .line
                    .to_string()
                    .contains(continuation.trim().trim_matches('*'))),
                printed
            );
        }
        if skip_rows.is_none() {
            let later = crate::history_cell::AgentMarkdownCell::new(
                "Later reply".into(),
                app.config.cwd.as_path(),
            );
            app.insert_history_cell(&mut tui, Box::new(later));
        }
        app.open_transcript_overlay(&mut tui);
        let cell =
            crate::history_cell::AgentMarkdownCell::new(after.to_owned(), app.config.cwd.as_path());
        let width = app
            .chat_widget
            .history_wrap_width(tui.terminal.last_known_screen_size.width);
        let rows = cell.scrollback_lines(width, app.chat_widget.history_render_mode());
        let corrected = AppEvent::CorrectFlushedAgentMessage {
            item,
            cell,
            preserve_scrollback: true,
        };
        // With the overlay open, a destructive reflow would stay pending until dismissal.
        app.transcript_reflow.mark_ran_during_stream();
        boxed_future!(app.handle_event(&mut tui, &mut server, corrected)).await?;
        assert!(!app.transcript_reflow.has_pending_reflow());
        let appended = &app.deferred_history_lines;
        let Some(skip_rows) = skip_rows else {
            let mut hint = Vec::new();
            app.prepend_transcript_hint(&mut hint, tui.terminal.last_known_screen_size.width);
            assert!(!hint.is_empty());
            assert_eq!(appended, &hint);
            continue;
        };
        if skip_rows == 0 {
            assert_eq!(appended[0].line.to_string(), "");
        }
        assert_eq!(&appended[usize::from(skip_rows == 0)..], &rows[skip_rows..]);
    }
    Ok(())
}

#[tokio::test]
async fn passive_native_correction_retires_a_deferred_stream_fragment() -> Result<()> {
    use crate::history_cell::AgentMarkdownCell;
    use crate::history_cell::AgentMessageCell;

    let mut app = make_test_app().await;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let item = ("turn".to_owned(), "reply".to_owned());
    app.insert_history_cell(
        &mut tui,
        Box::new(AgentMessageCell::new(
            vec!["Printed prefix".into()],
            /*is_first_line*/ true,
        )),
    );
    let mut partial = AgentMarkdownCell::new("Printed prefix\n\nOld tail".into(), &app.config.cwd);
    partial.interrupted_item = Some(item.clone());
    app.handle_consolidate_agent_message(
        &mut tui,
        partial,
        /*emitted_cells*/ 2,
        crate::app_event::ConsolidationScrollbackReflow::Preserve,
        Some(Box::new(AgentMessageCell::new(
            vec!["Old tail".into()],
            /*is_first_line*/ false,
        ))),
    )?;
    let cell = AgentMarkdownCell::new("Printed prefix\n\nSaved tail".into(), &app.config.cwd);
    app.apply_stream_event(
        &mut tui,
        AppEvent::CorrectFlushedAgentMessage {
            item,
            cell,
            preserve_scrollback: true,
        },
    )?;
    app.flush_native_history(&mut tui);
    let printed = tui
        .pending_history_lines_for_test()
        .iter()
        .map(|row| row.line.to_string().trim_end().to_owned())
        .collect::<Vec<_>>()
        .join("\n");
    insta::assert_snapshot!(printed, @r"
    • Printed prefix

      Saved tail
    ");
    Ok(())
}

#[tokio::test]
async fn recovered_native_tail_prints_before_a_pending_reply() -> Result<()> {
    let mut app = make_test_app().await;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let pending = crate::history_cell::PendingAgentMessageCell(("turn".into(), "later".into()));
    app.insert_history_cell(&mut tui, Box::new(pending));
    let mut reply = crate::history_cell::AgentMarkdownCell::new(
        "Recovered reply".into(),
        app.config.cwd.as_path(),
    );
    reply.completed_item_id = Some("earlier".into());
    let order = crate::thread_transcript::RecoveryOrder {
        replies: [("earlier".into(), 0), ("later".into(), 1)].into(),
        last_end: 2,
        ..Default::default()
    };
    app.insert_recovered_history_cell(&mut tui, Box::new(reply), &order);
    let printed = tui
        .pending_history_lines_for_test()
        .iter()
        .map(|line| line.line.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    insta::assert_snapshot!(printed.trim(), @"• Recovered reply");
    Ok(())
}

#[tokio::test]
#[expect(
    clippy::await_holding_invalid_type,
    reason = "Exercise the recovery timeout while the history store is locked."
)]
async fn quiet_cloud_recovery_keeps_the_draft() -> Result<()> {
    use codex_app_server_client::CLOUD_RECOVERY_NETWORK_BLOCKED;
    use codex_app_server_client::CloudRecoverySignInChanged;
    #[derive(Clone, Copy, PartialEq)]
    enum HistoryCase {
        Unchanged,
        SwitchThread,
        Changed,
        RepeatedCursor,
        ScanLimit,
        LongSteer(Receipt),
        DelayedHistory,
        DelayedAdmission,
        MissingAdmission,
        PersistentEmpty,
        FinishedLive,
        DelayedLive(usize),
        BeforeDelta,
        MissingLive,
        AmbiguousInterruption,
        ScopedFragment,
        HiddenCompletion,
        Interrupted(Option<&'static str>),
        SignInChanged,
        GenericServer,
        InvalidRequest,
        NetworkBlocked,
        LockedStore,
    }
    #[derive(Clone, Copy, PartialEq)]
    enum Receipt {
        Absent,
        Saved,
        Legacy,
        RepeatedCursor,
    }
    const UNTIMED_PREFIX: &str = "Fin";
    const OFFLINE_PREFIX: &str = "Finish";
    const LONGER: &str = "Finished before sleep and after";
    use HistoryCase::*;
    for ((case, partial, wider, started_user), local_interrupt, terminal_window) in [
        Unchanged,
        SwitchThread,
        Changed,
        RepeatedCursor,
        ScanLimit,
        LongSteer(Receipt::Absent),
        LongSteer(Receipt::Saved),
        LongSteer(Receipt::Legacy),
        LongSteer(Receipt::RepeatedCursor),
        DelayedHistory,
        DelayedAdmission,
        MissingAdmission,
        PersistentEmpty,
        FinishedLive,
        // Complete between attachments or on the last scheduled sample.
        DelayedLive(/*running_reads*/ 21),
        DelayedLive(/*running_reads*/ 23),
        BeforeDelta,
        MissingLive,
        AmbiguousInterruption,
        Interrupted(None),
        Interrupted(Some("Finished")),
        Interrupted(Some(UNTIMED_PREFIX)),
        Interrupted(Some(OFFLINE_PREFIX)),
        Interrupted(Some(LONGER)),
        SignInChanged,
        GenericServer,
        InvalidRequest,
        NetworkBlocked,
        LockedStore,
    ]
    .into_iter()
    .map(|case| (case, false, false, false))
    .chain([
        (FinishedLive, false, false, true),
        (FinishedLive, true, false, false),
        (MissingLive, true, false, false),
        (Interrupted(None), true, false, false),
        (ScopedFragment, true, false, false),
        (HiddenCompletion, true, false, false),
        (FinishedLive, true, true, false),
        (FinishedLive, false, true, false),
    ])
    .map(|case| (case, false))
    .chain([((Interrupted(None), false, false, false), true)])
    .map(|(case, interrupt)| (case, interrupt, false))
    .chain([((FinishedLive, false, true, false), false, true)])
    {
        let destination = (case == SwitchThread).then(ThreadId::new);
        let (mut app, mut events, mut ops) = make_test_app_with_channels().await;
        let id = ThreadId::new();
        app.app_server_target = AppServerTarget::Cloud;
        let owned_window = wider && !terminal_window;
        if case == ScanLimit || terminal_window {
            app.local_settings.transcript_mode = crate::transcript_mode::TranscriptMode::Terminal;
        }
        let long_steer = matches!(case, LongSteer(_));
        if partial || owned_window || long_steer {
            app.local_settings.transcript_mode = crate::transcript_mode::TranscriptMode::Owned;
        }
        let long_fragment = matches!(case, ScopedFragment | HiddenCompletion);
        let interrupted = long_fragment || matches!(case, Interrupted(_) | AmbiguousInterruption);
        let provisional = case == Interrupted(None) && !partial;
        let later = case == Interrupted(Some(LONGER));
        let timed = case == Interrupted(Some(OFFLINE_PREFIX));
        let offline = timed || case == Interrupted(Some(UNTIMED_PREFIX)) || local_interrupt;
        let neighbor = (provisional && !local_interrupt) || long_fragment;
        let tail = test_agent_message("tail", "Later item");
        let opening = if case == DelayedAdmission {
            "Remote follow-up"
        } else {
            "Ready?"
        };
        let early_prompt = test_user_message("early-prompt", opening);
        let early_reply = test_agent_message("early-reply", "Checking");
        let ended = partial && !wider && case == FinishedLive;
        let delayed = matches!(case, DelayedLive(_));
        let gap = (case == FinishedLive || delayed) && !partial;
        let live =
            interrupted || delayed || matches!(case, FinishedLive | BeforeDelta | MissingLive);
        let status = if interrupted || long_steer {
            TurnStatus::Interrupted
        } else {
            TurnStatus::Completed
        };
        let saved_turns = if live {
            let items = vec![
                test_user_message("old-prompt", "Build status?"),
                test_agent_message(
                    "old-reply",
                    "Passed\n\n"
                        .repeat(if neighbor { 500 } else { 1 })
                        .trim_end(),
                ),
            ];
            let mut saved = test_turn("saved", TurnStatus::Completed, items);
            if ended {
                saved.status = TurnStatus::InProgress;
            }
            vec![saved]
        } else if matches!(case, PersistentEmpty | ScanLimit) {
            vec![test_turn("already-seen", TurnStatus::Completed, Vec::new())]
        } else {
            Vec::new()
        };
        let backend_id = crate::backend_id::BackendId::new();
        app.bind_test_backend(backend_id);
        app.enqueue_primary_thread_session(
            test_thread_session(id, app.config.cwd.to_path_buf()),
            saved_turns.clone(),
        )
        .await?;
        let (client, mut commands, _events) =
            codex_app_server_client::CloudClient::channel(/*capacity*/ 1);
        let mut server = AppServerSession::new(
            backend_id,
            codex_app_server_client::AppServerClient::Cloud(client),
            crate::ThreadParamsMode::Cloud,
        );
        let old_reply = test_agent_message("before-resize", "Before the visible window");
        let evicted = test_user_message("evicted", "Earlier prompt");
        if wider {
            // Seed a pre-disconnect item cursor using the existing paginated response.
            use crate::app::agents_overview::tests::overview_thread;
            let thread = overview_thread(
                id,
                /*parent_thread_id*/ None,
                "Current",
                ThreadStatus::Idle,
            );
            let (revert, ()) = tokio::join!(server.revert_thread(id, "discarded".into()), async {
                let read = commands.recv().await.unwrap();
                read.response.send(Ok(Ok(serde_json::json!({"thread":thread,"itemsBackwardsCursor":"before-resize","turnsBackwardsCursor":null})))).unwrap();
            });
            server
                .refresh_reverted_history(id, &revert?, &mut [])
                .await?;
        }
        let prefix = "Finished before sleep";
        let prefix = format!("{prefix}\n\n").repeat(if case == BeforeDelta { 500 } else { 1 });
        let prefix = prefix.trim_end();
        let reply = test_agent_message("live-reply", prefix);
        let question = test_user_message("live-prompt", "Can we ship?");
        let mut tui = crate::tui::test_support::make_test_tui()?;
        tui.set_alt_screen_enabled(/*enabled*/ !terminal_window);
        tui.set_owned_screen(/*owned*/ gap && wider)?;
        if live {
            // Startup also requests background terminals, outside this recovery mock.
            while events.try_recv().is_ok() {}
            if wider {
                // The next four events evict this prompt without removing its visible cell.
                app.ensure_thread_channel(id).store.lock().await.capacity = 4;
                app.enqueue_thread_notification(id, completed_item(id, "saved", evicted.clone()))
                    .await?;
                app.drain_outgoing_thread_events(/*reattached*/ None).await;
                drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
            }
            let mut notifications = vec![
                turn_started_notification(id, "missed"),
                if started_user {
                    ServerNotification::ItemStarted(ItemStartedNotification::new(
                        id.to_string(),
                        "missed".into(),
                        question.clone(),
                        /*started_at_ms*/ 1,
                    ))
                } else {
                    completed_item(id, "missed", question.clone())
                },
                if interrupted {
                    agent_message_delta_notification(id, "missed", "live-reply", prefix)
                } else {
                    completed_item(id, "missed", reply.clone())
                },
                turn_completed_notification(id, "missed", status.clone()),
            ];
            if case == BeforeDelta {
                // Only the prompt was observed before the stream disappeared.
                notifications.truncate(2);
            } else if delayed {
                notifications.pop();
                if case == DelayedLive(/*running_reads*/ 23) {
                    let delta = agent_message_delta_notification(id, "missed", "tail", "Later");
                    notifications.push(delta);
                }
            } else if offline {
                // The interruption is first observed in history after reconnecting.
                notifications.pop();
            }
            if neighbor {
                notifications.insert(
                    3,
                    agent_message_delta_notification(id, "missed", "tail", "Later"),
                );
                notifications.insert(4, completed_item(id, "missed", tail.clone()));
            }
            if later {
                notifications.extend([
                    turn_started_notification(id, "later"),
                    completed_item(id, "later", tail.clone()),
                    turn_completed_notification(id, "later", TurnStatus::Completed),
                ]);
            }
            if ended {
                // The saved header is still running locally when another turn starts.
                notifications.push(turn_started_notification(id, "next"));
                notifications.splice(
                    1..1,
                    [
                        completed_item(id, "missed", early_prompt.clone()),
                        completed_item(id, "missed", early_reply.clone()),
                    ],
                );
                notifications.insert(
                    0,
                    turn_completed_notification(id, "saved", TurnStatus::Completed),
                );
            }
            for notification in notifications {
                app.enqueue_thread_notification(id, notification).await?;
            }
            app.drain_outgoing_thread_events(/*reattached*/ None).await;
            if interrupted || gap {
                drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
            }
            if offline {
                assert_eq!(
                    app.chat_widget.streamed_answers().get("live-reply"),
                    Some(&("missed".to_owned(), prefix.to_owned()))
                );
            }
            if !interrupted && case != BeforeDelta {
                assert_eq!(app.chat_widget.last_agent_markdown_text(), Some(prefix));
            }
        }
        let mut client_id = String::from("another-client");
        if long_steer {
            app.enqueue_thread_notification(id, turn_started_notification(id, "missed"))
                .await?;
            app.drain_outgoing_thread_events(/*reattached*/ None).await;
        }
        if long_steer || matches!(case, DelayedAdmission | MissingAdmission) {
            use crate::app_server_session::user_message_submission::UserMessageAdmission;
            app.chat_widget
                .apply_external_edit("Remote follow-up".into());
            app.chat_widget.handle_key_event(KeyCode::Enter.into());
            let op = next_user_turn_op(&mut ops);
            let Op::UserTurn {
                client_user_message_id,
                ..
            } = &op
            else {
                unreachable!()
            };
            client_id.clone_from(client_user_message_id);
            app.chat_widget.user_message_admitted(
                UserMessageAdmission::Steered("missed".into()),
                &op,
                &client_id,
            );
        }
        tokio::time::pause();
        if local_interrupt {
            app.chat_widget.apply_external_edit("Before Esc".into());
            app.chat_widget.handle_key_event(KeyCode::Tab.into());
        }
        if local_interrupt || long_steer {
            app.chat_widget.handle_key_event(KeyCode::Esc.into());
            assert!(
                std::iter::from_fn(|| events.try_recv().ok())
                    .any(|event| matches!(event, AppEvent::CodexOp(Op::Interrupt)))
                    || matches!(ops.try_recv(), Ok(Op::Interrupt))
            );
            app.try_submit_active_thread_op_via_app_server(&mut server, id, &AppCommand::Interrupt)
                .await?;
            let command = commands.recv().await.unwrap();
            assert!(
                matches!(command.operation, codex_app_server_client::CloudOperation::Request(request)
                if matches!(request.as_ref(), ClientRequest::TurnInterrupt { params, .. } if params.turn_id == "missed"))
            );
            command
                .response
                .send(Ok(Ok(serde_json::json!({}))))
                .unwrap();
        }
        disconnect_cloud_stream(&mut app, &server, id).await;
        app.chat_widget.apply_external_edit("queued prompt".into());
        app.chat_widget
            .handle_key_event(KeyEvent::from(KeyCode::Enter));
        app.chat_widget.apply_external_edit("unsent draft".into());
        if case == LockedStore {
            let store = Arc::clone(&app.ensure_thread_channel(id).store);
            while events.try_recv().is_ok() {}
            let locked = store.try_lock().unwrap();
            let mut attempt = app.reconnect.cloud_resume.take().unwrap();
            let outcome =
                tokio::time::timeout(Duration::from_secs(/*secs*/ 16), &mut attempt.task).await??;
            drop(locked);
            app.finish_cloud_resume(&mut tui, &mut server, attempt, outcome)
                .await?;
            assert!(commands.try_recv().is_err() && app.reconnect.cloud_resume.is_none());
            assert_eq!(app.chat_widget.composer_text_with_pending(), "unsent draft");
            insta::assert_snapshot!(next_history_message(&mut events), @"■ Cloud could not restore the reply stream in time. Your draft is still here.");
            tokio::time::resume();
            continue;
        }
        // Suspend after losing the connection. Only the recovery task wakes the UI.
        let stalled = commands.recv().await.unwrap();
        tokio::time::advance(Duration::from_secs(/*secs*/ 300)).await;
        let mut attempt = app.reconnect.cloud_resume.take().unwrap();
        let outcome =
            tokio::time::timeout(Duration::from_secs(/*secs*/ 1), &mut attempt.task).await??;
        assert!(stalled.response.is_closed());
        app.finish_cloud_resume(&mut tui, &mut server, attempt, outcome)
            .await?;
        assert!(app.reconnect.cloud_resume.is_some());
        assert!(app.chat_widget.thread_stream_disconnected);
        let command = commands.recv().await.unwrap();
        let codex_app_server_client::CloudOperation::ResumeDisconnectedThread {
            mut release,
            require_history,
            ..
        } = command.operation
        else {
            panic!("expected idle attachment")
        };
        assert!(!require_history);
        let mut thread = crate::app::agents_overview::tests::overview_thread(
            id,
            /*parent_thread_id*/ None,
            "Current",
            ThreadStatus::Idle,
        );
        thread.cwd = app.config.cwd.clone().into();
        thread.history_mode = ThreadHistoryMode::Paginated;
        let response = serde_json::json!({"thread":thread,"model":"gpt-5.5","modelProvider":thread.model_provider,"cwd":thread.cwd,"approvalPolicy":"never","approvalsReviewer":"user","sandbox":{"type":"readOnly"}});
        command.response.send(Ok(Ok(response.clone()))).unwrap();
        let mut attempt = app.reconnect.cloud_resume.take().unwrap();
        let mut reads = Vec::new();
        let mut original_pages = Vec::new();
        let mut scanned = 0;
        const FINAL_READ: usize = 7 * 3 + 5;
        let mut samples = 0_usize;
        let outcome = loop {
            tokio::select! {
                outcome = &mut attempt.task => {
                    let outcome = outcome?;
                    if !delayed || outcome.is_ok() {
                        break outcome;
                    }
                    // A lagging read must retire the unchecked stream without installing it.
                    assert!(samples < FINAL_READ && samples.is_multiple_of(3));
                    assert!(release.await.is_err());
                    app.finish_cloud_resume(&mut tui, &mut server, attempt, outcome).await?;
                    assert!(app.chat_widget.thread_stream_disconnected);
                    attempt = app.reconnect.cloud_resume.take().unwrap();
                    let next = commands.recv().await.unwrap();
                    let codex_app_server_client::CloudOperation::ResumeDisconnectedThread { release: fresh, .. }
                        = next.operation else {
                        panic!("expected another attachment");
                    };
                    release = fresh;
                    next.response.send(Ok(Ok(response.clone()))).unwrap();
                }
                Some(read) = commands.recv() => {
                    let codex_app_server_client::CloudOperation::Request(request) = read.operation else {
                        panic!("expected paginated recovery history");
                    };
                    // The remote turn becomes visible between the first two reads.
                    let changed = (case == DelayedAdmission && reads.len() >= 4) || (case == Changed && !reads.is_empty());
                    let response = match *request {
                        ClientRequest::ThreadTurnsList { .. } if case == ScanLimit => {
                            reads.push("turns");
                            serde_json::json!({"data": [], "nextCursor": "older-turns"})
                        }
                        ClientRequest::ThreadTurnsList { params, .. } if ended && params.cursor.is_some() => {
                            let turns = (reads.iter().filter(|p| **p == "turns").count() != 2).then(|| test_turn("saved", TurnStatus::Completed, vec![]));
                            serde_json::json!({"data": turns.into_iter().collect::<Vec<_>>(), "nextCursor": null})
                        }
                        ClientRequest::ThreadTurnsList { .. } => {
                            reads.push("turns");
                            samples += 1;
                            let running = matches!(case, DelayedLive(running_reads) if samples <= running_reads);
                            let status = if running { TurnStatus::InProgress } else { status.clone() };
                            let turn = test_turn("missed", status, Vec::new());
                            let mut turns: Vec<_> = (changed || live || long_steer).then_some(turn).into_iter().collect();
                            if later {
                                turns.insert(0,test_turn("later",TurnStatus::Completed,Vec::new()));
                            }
                            if ended {
                                turns.insert(0, test_turn("next",TurnStatus::Completed,Vec::new()));
                            }
                            if live && !ended {
                                turns.push(test_turn("saved", TurnStatus::Completed, Vec::new()));
                                if partial && case == MissingLive { turns.push(test_turn("older", TurnStatus::Completed, Vec::new())); }
                            }
                            serde_json::json!({
                                "data": turns,
                                "nextCursor": (ended || (case == DelayedHistory && reads.len() == 1)).then_some("next-turn"),
                            })
                        }
                        ClientRequest::ThreadItemsList { params, .. } if case == BeforeDelta && params.cursor.is_none() => {
                            reads.push("newest");
                            let data = (reads.iter().filter(|p| **p == "turns").count() == 3).then(|| serde_json::json!({"turnId":"missed","item":reply}));
                            serde_json::json!({"data":data.as_slice(), "nextCursor":"older"})
                        }
                        ClientRequest::ThreadItemsList { params, .. } if long_fragment && params.turn_id.is_some() => {
                            reads.push("scoped");
                            assert_eq!(params.turn_id.as_deref(), Some("missed"));
                            let (items, next) = if let Some(cursor) = params.cursor {
                                assert_eq!(cursor, codex_app_server_protocol::ThreadItemsListCursor::Opaque("turn-page".into()));
                                // Completion order can leave a row from this turn behind an older turn.
                                let mut items = vec![&question];
                                if case == HiddenCompletion { items.push(&reply); }
                                (items, None)
                            } else {
                                (vec![&tail], Some("turn-page"))
                            };
                            let data = items.iter().map(|item| serde_json::json!({"turnId":"missed","item":item})).collect::<Vec<_>>();
                            serde_json::json!({"data":data,"nextCursor":next})
                        }
                        ClientRequest::ThreadItemsList { params, .. } if case == ScanLimit => {
                            // Pages of hidden items still count against the scan budget.
                            reads.push("items");
                            scanned += params.limit.unwrap() as usize;
                            serde_json::json!({"data": [], "nextCursor": scanned.to_string()})
                        }
                        ClientRequest::ThreadItemsList { params, .. } => {
                            reads.push("items");
                            let answer = ThreadItemPayload::UserMessage {
                                id: "new-user-message".into(),
                                client_id: Some(client_id.clone()),
                                content: vec![UserInput::Text { text: "Remote follow-up".into(), text_elements: Vec::new() }],
                            };
                            if let LongSteer(receipt) = case {
                                let cursor = "turn-page";
                                let (data, next) = if let Some(turn) = params.turn_id {
                                    assert_eq!(turn, "missed");
                                    reads.push("scoped");
                                    if let Some(next) = params.cursor {
                                        assert_eq!(next, codex_app_server_protocol::ThreadItemsListCursor::Opaque(cursor.into()));
                                        match receipt {
                                            Receipt::Absent => (None, None),
                                            Receipt::Saved => (Some(answer), None),
                                            Receipt::Legacy => (Some(question.clone()), None),
                                            Receipt::RepeatedCursor => (None, Some(cursor.to_string())),
                                        }
                                    } else {
                                        (Some(reply.clone()), Some(cursor.to_string()))
                                    }
                                } else {
                                    scanned += params.limit.unwrap() as usize;
                                    (params.cursor.is_none().then(|| reply.clone()), Some(scanned.to_string()))
                                };
                                let row = data.map(|item| serde_json::json!({"turnId":"missed","item":item}));
                                read.response.send(Ok(Ok(serde_json::json!({"data":row.as_slice(),"nextCursor":next})))).unwrap();
                                continue;
                            }
                            let row = serde_json::json!({"turnId":"missed","item":if live { &reply } else { &answer }});
                            // The last normal read has the live reply, but still lacks the final answer.
                            let finished_live = case == FinishedLive || (delayed && samples >= FINAL_READ - 2);
                            let mut rows: Vec<_> = (changed || finished_live || (partial && !interrupted)).then_some(row).into_iter().collect();
                            if delayed && !finished_live && samples > 3 {
                                rows.push(serde_json::json!({"turnId":"missed","item":test_agent_message("live-reply", UNTIMED_PREFIX)}));
                            }
                            if changed && case == DelayedAdmission {
                                rows.push(serde_json::json!({"turnId":"missed","item":early_prompt}));
                            }
                            if let Interrupted(Some(text)) = case {
                                rows.push(serde_json::json!({
                                    "turnId": "missed",
                                    "item": test_agent_message("live-reply", text),
                                    "startedAtMs": timed.then_some(1)
                                }));
                            }
                            if case == FinishedLive || (delayed && samples == FINAL_READ) || later || neighbor || case == AmbiguousInterruption {
                                let turn = if later { "later" } else { "missed" };
                                rows.insert(0, serde_json::json!({"turnId":turn,"item":tail}));
                            }
                            if live {
                                // The first sample has a hole. Later windows start after the early exchange.
                                if !partial || case != FinishedLive || reads.iter().filter(|p| **p == "turns").count() > 1 {
                                    if gap {
                                        rows.push(serde_json::json!({"turnId":"missed","item":early_reply}));
                                        rows.push(serde_json::json!({"turnId":"missed","item":early_prompt}));
                                    }
                                    rows.push(serde_json::json!({"turnId":"missed","item":question}));
                                } else if ended {
                                    rows.push(serde_json::json!({"turnId":"missed","item":early_reply}));
                                }
                                if !partial || wider || long_fragment {
                                    rows.extend(saved_turns[0].items.iter().rev().map(|item| serde_json::json!({"turnId":"saved","item":item})));
                                    if wider {rows.push(serde_json::json!({"turnId":"saved","item": old_reply}));}
                                } else if case == MissingLive {
                                    // The older row proves that the page spans the missing saved exchange.
                                    rows.push(serde_json::json!({"turnId":"older","item":answer}));
                                }
                            }
                            if partial && params.cursor.is_some() { rows.clear(); }
                            serde_json::json!({
                                "data": rows,
                                "nextCursor": if partial { Some(reads.len().to_string()) } else { (case == RepeatedCursor).then(||"same-page".to_string()) },
                            })
                        }
                        _ => panic!("expected paginated recovery history"),
                    };
                    if provisional && original_pages.len() < 2 { original_pages.push(response.clone()); }
                    // Each page arrives promptly, but the full read takes over 15 seconds.
                    tokio::time::advance(Duration::from_secs(/*secs*/ 10)).await;
                    let server_error = |code, message| Ok(Err(codex_app_server_protocol::JSONRPCErrorError {
                        code,
                        message,
                        data: None,
                    }));
                    let response = match (case, reads.len()) {
                        (SignInChanged, 1) => Err(std::io::Error::other(CloudRecoverySignInChanged)),
                        (GenericServer, 1) => server_error(-32000, CloudRecoverySignInChanged.to_string()),
                        (InvalidRequest, 1) => server_error(-32602, "Recovery history request was rejected".into()),
                        (NetworkBlocked, 1) => server_error(-32000, CLOUD_RECOVERY_NETWORK_BLOCKED.into()),
                        _ => Ok(Ok(response)),
                    };
                    read.response.send(response).unwrap();
                }
            }
        };
        match case {
            LongSteer(_) => {}
            ScopedFragment | HiddenCompletion => {
                assert_eq!(reads.iter().filter(|page| **page == "turns").count(), 3);
                assert_eq!(reads.iter().filter(|page| **page == "scoped").count(), 2);
            }
            LockedStore => unreachable!(),
            ScanLimit => {
                assert_eq!(scanned, crate::app_server_session::HISTORY_ITEM_SCAN_LIMIT);
                assert_eq!(reads.iter().filter(|&&read| read == "turns").count(), 1);
            }
            FinishedLive | MissingLive | Interrupted(None) if partial => assert_eq!(
                reads.iter().filter(|page| **page == "turns").count(),
                if wider { 2 } else { 3 }
            ),
            RepeatedCursor => assert_eq!(reads, ["turns", "items", "items"].repeat(3)),
            BeforeDelta => assert_eq!(reads, ["turns", "newest", "items"].repeat(3)),
            DelayedLive(_) => assert_eq!(reads, ["turns", "items"].repeat(FINAL_READ)),
            PersistentEmpty
            | MissingLive
            | AmbiguousInterruption
            | Interrupted(None)
            | DelayedAdmission
            | MissingAdmission => {
                assert_eq!(reads, ["turns", "items"].repeat(3))
            }
            SignInChanged | GenericServer | InvalidRequest | NetworkBlocked => {
                assert_eq!(reads, ["turns"]);
            }
            DelayedHistory | Changed => assert_eq!(reads, ["turns", "items", "turns", "items"]),
            Unchanged | SwitchThread | FinishedLive | Interrupted(Some(_)) => {
                assert_eq!(reads, ["turns", "items"])
            }
        }
        let expected_queue = if local_interrupt {
            vec!["Before Esc", "queued prompt"]
        } else {
            vec!["queued prompt"]
        };
        assert_eq!(app.chat_widget.queued_user_message_texts(), expected_queue);
        assert!(
            !std::iter::from_fn(|| ops.try_recv().ok()).any(|op| matches!(op, Op::UserTurn { .. }))
        );
        // The UI event handler must return even when the worker withholds its final ACK.
        tokio::time::timeout(
            Duration::from_secs(/*secs*/ 1),
            app.finish_cloud_resume(&mut tui, &mut server, attempt, outcome),
        )
        .await??;
        let installed = if let Ok((ack, _)) = release.await {
            if let Some(side) = destination {
                let mut session = test_thread_session(side, app.config.cwd.to_path_buf());
                session.model_provider_id = app.chat_widget.quota_provider_id().to_owned();
                app.ensure_thread_channel(side)
                    .store
                    .lock()
                    .await
                    .set_session(session, Vec::new());
                app.threads
                    .side_threads
                    .insert(side, SideThreadState::new(id));
                let key = TuiEvent::Key(KeyCode::Backspace.into());
                boxed_future!(app.handle_tui_event(&mut tui, &mut server, key)).await?;
                assert_eq!(app.chat_widget.composer_text_with_pending(), "unsent draf");
                assert_eq!(
                    app.chat_widget.queued_user_message_texts(),
                    ["queued prompt"]
                );
                let select = app.select_agent_thread(&mut tui, &mut server, side);
                drive_automatic_recovery(select, &mut commands).await?;
            }
            if case == Unchanged {
                app.chat_widget
                    .show_transcript_export_file_prompt(/*loaded_only*/ false);
                app.chat_widget.handle_paste(".draft".into());
            }
            let mut area = tui.terminal.viewport_area;
            area.y = 4;
            tui.terminal.set_viewport_area(area);
            ack.send(Ok(())).unwrap();
            let mut attempt = app.reconnect.cloud_resume.take().unwrap();
            let outcome = (&mut attempt.task).await?;
            drive_automatic_recovery(
                app.finish_cloud_resume(&mut tui, &mut server, attempt, outcome),
                &mut commands,
            )
            .await?;
            assert_eq!(tui.terminal.viewport_area.y, 4);
            if case == Unchanged {
                app.chat_widget.handle_key_event(KeyCode::Enter.into());
            }
            if case == Changed {
                let status = ServerNotification::ThreadStatusChanged(
                    codex_app_server_protocol::ThreadStatusChangedNotification {
                        thread_id: id.to_string(),
                        status: ThreadStatus::Active {
                            active_flags: Vec::new(),
                        },
                    },
                );
                app.handle_app_server_event(
                    &server,
                    AppServerEvent::CloudInventoryChanged(Some(Box::new(status))),
                )
                .await;
            }
            if local_interrupt {
                assert_eq!(
                    app.chat_widget.queued_user_message_texts(),
                    ["queued prompt"]
                );
            }
            let reconnected = AppServerEvent::ThreadStreamReconnected(id.to_string());
            app.handle_app_server_event(&server, reconnected).await;
            if case == Changed {
                let queued = app.chat_widget.queued_user_message_texts();
                assert_eq!(queued, ["queued prompt"]);
                app.enqueue_thread_notification(id, turn_started_notification(id, "remote"))
                    .await?;
                app.enqueue_thread_notification(
                    id,
                    turn_completed_notification(id, "remote", TurnStatus::Completed),
                )
                .await?;
                app.drain_outgoing_thread_events(/*reattached*/ None).await;
            }
            true
        } else {
            false
        };
        tokio::time::resume();
        let recovered_live = provisional
            || delayed
            || matches!(
                case,
                FinishedLive | BeforeDelta | Interrupted(Some(_)) | ScopedFragment
            );
        let must_reopen = !recovered_live
            && !matches!(
                case,
                Unchanged
                    | SwitchThread
                    | Changed
                    | DelayedAdmission
                    | DelayedHistory
                    | LongSteer(_)
            );
        assert!(app.reconnect.cloud_resume.is_none());
        assert!(commands.try_recv().is_err());
        assert_eq!(installed, !must_reopen);
        assert_eq!(app.chat_widget.thread_stream_disconnected, must_reopen);
        let app_events: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
        if case == DelayedAdmission {
            let ranks = app_events.iter().filter_map(|event| match event {
                AppEvent::InsertRecoveredHistoryCell { cell, order }
                    if cell.as_any().is::<UserHistoryCell>() =>
                {
                    Some((
                        order.position(cell.as_ref()).unwrap(),
                        order.prompts[&client_id],
                    ))
                }
                _ => None,
            });
            assert!(ranks.eq([(1, 2)]));
        }
        if case == FinishedLive && !gap {
            let rendered = app_events
                .iter()
                .filter_map(|event| match event {
                    AppEvent::InsertHistoryCell(cell) => {
                        Some(lines_to_single_string(&cell.display_lines(/*width*/ 120)))
                    }
                    _ => None,
                })
                .filter(|text| text.contains("Can we ship?"))
                .count();
            assert_eq!(rendered, 1);
        }
        if case == Unchanged {
            assert!(app_events.iter().any(|e| matches!(e,AppEvent::ExportTranscript {destination:TranscriptExportDestination::File(p), loaded_only: false} if p.to_string_lossy().contains(".draft"))));
        }
        if let LongSteer(receipt) = case {
            let expected = match receipt {
                Receipt::Absent => Some("Remote follow-up"),
                Receipt::Saved => Some("queued prompt"),
                Receipt::Legacy | Receipt::RepeatedCursor => None,
            };
            if let Some(expected) = expected {
                assert_matches!(next_user_turn_op(&mut ops), Op::UserTurn { items, .. }
                    if matches!(items.as_slice(), [UserInput::Text { text, .. }] if text == expected));
            } else {
                assert_eq!(
                    app.chat_widget.queued_user_message_texts(),
                    ["queued prompt", "Remote follow-up"]
                );
            }
            assert!(!app_events.iter().any(is_user_turn));
            assert!(
                !std::iter::from_fn(|| ops.try_recv().ok())
                    .any(|op| matches!(op, Op::UserTurn { .. }))
            );
            assert!(scanned >= crate::app_server_session::HISTORY_ITEM_SCAN_LIMIT);
            assert_eq!(reads.iter().filter(|r| **r == "scoped").count(), 2);
            assert_eq!(app.chat_widget.composer_text_with_pending(), "unsent draft");
            continue;
        }
        let dispatched = app_events
            .iter()
            .filter(|event| is_user_turn(event))
            .count();
        let submitted = std::iter::from_fn(|| ops.try_recv().ok())
            .filter(|op| matches!(op, Op::UserTurn { .. }))
            .count()
            + dispatched;
        assert_eq!(
            submitted,
            usize::from(!must_reopen && destination.is_none())
        );
        if let Some(side) = destination {
            assert_eq!(app.current_displayed_thread_id(), Some(side));
            assert_eq!(app.chat_widget.thread_id(), Some(side));
            continue;
        }
        let expected_draft = if local_interrupt {
            "Before Esc\nunsent draft"
        } else {
            "unsent draft"
        };
        assert_eq!(app.chat_widget.composer_text_with_pending(), expected_draft);
        if must_reopen {
            let rendered = app_events
                .into_iter()
                .filter_map(|event| match event {
                    AppEvent::InsertHistoryCell(cell) => {
                        Some(lines_to_single_string(&cell.display_lines(/*width*/ 120)))
                    }
                    _ => None,
                })
                .last()
                .unwrap();
            insta::allow_duplicates! {
                match case {
                    InvalidRequest => insta::assert_snapshot!(rendered, @"■ Recovery history request was rejected"),
                    SignInChanged | GenericServer => insta::assert_snapshot!(rendered, @"■ Your cloud sign-in changed or expired. Sign in again to access this conversation."),
                    NetworkBlocked => insta::assert_snapshot!(rendered, @"■ The current network policy blocks cloud reconnection."),
                    RepeatedCursor | PersistentEmpty | ScanLimit | MissingLive | MissingAdmission | AmbiguousInterruption | HiddenCompletion | Interrupted(None) => insta::assert_snapshot!(rendered, @"■ Cloud conversation history is unavailable. Sending is paused and your draft is saved here."),
                    ScopedFragment | LongSteer(_) | LockedStore | Unchanged | SwitchThread | Changed | DelayedAdmission | FinishedLive | DelayedLive(_) | BeforeDelta | Interrupted(Some(_)) | DelayedHistory => unreachable!(),
                }
            }
            let queued = app.chat_widget.queued_user_message_texts();
            assert_eq!(queued, ["queued prompt"]);
        } else if interrupted || gap {
            // The marker can drain a held final and clear the disconnect before its correction runs.
            for event in app_events.into_iter().filter(|e| !is_user_turn(e)) {
                boxed_future!(app.handle_event(&mut tui, &mut server, event)).await?;
            }
            if !offline {
                assert_eq!(tui.terminal.viewport_area.y, 4);
            }
        }
        if gap || neighbor {
            assert_eq!(tui.is_owned_screen(), owned_window);
            let messages = ["Can we ship?", "Ready?", "Checking", prefix, "Later item"];
            let rendered = app
                .transcript_cells
                .iter()
                .flat_map(|cell| cell.display_lines(/*width*/ 120))
                .map(|line| line.to_string())
                .filter_map(|line| messages.into_iter().find(|&text| line.contains(text)))
                .collect::<Vec<_>>()
                .join("\n");
            if neighbor {
                insta::allow_duplicates! { insta::assert_snapshot!(rendered, @"Can we ship?\nFinished before sleep\nLater item"); }
            } else {
                insta::allow_duplicates! { insta::assert_snapshot!(rendered, @"Can we ship?\nReady?\nChecking\nFinished before sleep\nLater item"); }
            }
        }
        // Stored and copied fragments retain the wire text, including its line endings.
        let expected = if later { LONGER } else { prefix };
        if interrupted {
            let rendered = app
                .transcript_cells
                .iter()
                .filter_map(|c| c.copy_source())
                .filter(|s| s.starts_with("Finished"));
            assert_eq!(rendered.collect::<Vec<_>>(), [expected]);
        }
        if later || matches!(case, FinishedLive | ScopedFragment) {
            let copied = app.chat_widget.last_agent_markdown_text();
            assert_eq!(copied, Some("Later item"));
        }
        if matches!(case, FinishedLive | ScopedFragment) && (partial || wider) {
            assert!(app.scrollback_has_older_history);
            let cursor = server.begin_older_history_page(id).unwrap();
            let mut rows = saved_turns[0]
                .items
                .iter()
                .rev()
                .map(|item| serde_json::json!({"turnId":"saved","item":item}))
                .collect::<Vec<_>>();
            if wider {
                assert_eq!(cursor, "before-resize");
                rows.push(serde_json::json!({"turnId":"saved","item":evicted}));
                rows.push(serde_json::json!({"turnId":"saved","item":old_reply}));
            }
            let page = serde_json::from_value(serde_json::json!({"data":rows,"nextCursor":null}))?;
            let cells = app.transcript_cells.len();
            tui.set_owned_screen(/*owned*/ !terminal_window)?;
            if terminal_window {
                app.open_transcript_overlay(&mut tui);
            }
            app.handle_older_history_page(&mut tui, &mut server, id, &cursor, Ok(page))
                .await?;
            tui.set_owned_screen(/*owned*/ false)?;
            assert!(!app.scrollback_has_older_history);
            assert_eq!(app.chat_widget.composer_text_with_pending(), expected_draft);
            let saved = app.ensure_thread_channel(id).store.lock().await.turns[0].clone();
            assert_eq!(saved.status, TurnStatus::Completed);
            if wider {
                assert_eq!(saved.items[0].payload, old_reply);
                assert_eq!(saved.items[1].payload, evicted);
                let prompts = app
                    .transcript_cells
                    .iter()
                    .filter_map(|cell| cell.as_any().downcast_ref::<UserHistoryCell>())
                    .map(|cell| cell.message.as_str())
                    .filter(|s| *s == "Earlier prompt")
                    .collect::<Vec<_>>();
                insta::allow_duplicates! { insta::assert_snapshot!(prompts.join("\n"), @"Earlier prompt"); }
                let texts = app.transcript_cells.iter().filter_map(|c| c.copy_source());
                let value = "Before the visible window";
                assert!(
                    texts
                        .filter(|s| s.trim() == value)
                        .map(str::trim)
                        .eq([value])
                );
            } else {
                assert_eq!(app.transcript_cells.len(), cells);
                assert_eq!(saved.items, saved_turns[0].items);
            }
        }
        let store = app.ensure_thread_channel(id).store.lock().await;
        if matches!(case, Changed | DelayedAdmission) {
            assert_eq!(store.turns.len(), 1);
            assert_eq!(store.turns[0].id, "missed");
            let items = &store.turns[0].items;
            if case == DelayedAdmission {
                assert_eq!(items.len(), 2);
                assert_eq!(items[0].payload, early_prompt);
            } else {
                assert_eq!(items.len(), 1);
            }
            assert_eq!(items.last().unwrap().id(), "new-user-message");
        } else if case == BeforeDelta {
            let restored = &store.turns[1];
            assert_eq!(restored.status, TurnStatus::Completed);
            let items = restored.item_payloads().collect::<Vec<_>>();
            assert_eq!(items, [&question, &reply]);
            drop(store);
            assert_eq!(app.chat_widget.last_agent_markdown_text(), Some(prefix));
        } else if case == FinishedLive || delayed {
            assert_eq!(store.turns.len(), if ended { 3 } else { 2 });
            assert_eq!(store.turns[0].id, "saved");
            let items = store.turns[1].item_payloads().collect::<Vec<_>>();
            if ended {
                assert_eq!(
                    items,
                    [&early_prompt, &early_reply, &question, &reply, &tail]
                );
            } else if gap {
                assert_eq!(
                    items,
                    [&question, &early_prompt, &early_reply, &reply, &tail]
                );
            } else {
                assert_eq!(items, [&question, &reply, &tail]);
            }
        } else if case == ScopedFragment {
            assert!(store.turns[1].items.iter().all(|r| r.id() != "live-reply"));
        } else if provisional {
            assert!(store.turns[1].items.iter().all(|r| r.id() != "live-reply"));
            drop(store);
            // The next attachment still lacks the row, then sees a stale prefix, then a final.
            for (saved, done) in [
                (None, false),
                (Some(prefix), false),
                (Some("Finish"), false),
                (Some("Finished"), true),
            ] {
                let mut pages = original_pages.clone();
                if let Some(text) = saved {
                    pages[1]["data"].as_array_mut().unwrap().insert(usize::from(neighbor), serde_json::json!({
                        "turnId":"missed", "item":test_agent_message("live-reply",text), "completedAtMs":done.then_some(2)
                    }));
                }
                disconnect_cloud_stream(&mut app, &server, id).await;
                let command = commands.recv().await.unwrap();
                let codex_app_server_client::CloudOperation::ResumeDisconnectedThread {
                    release,
                    ..
                } = command.operation
                else {
                    panic!("expected reattachment");
                };
                command.response.send(Ok(Ok(response.clone()))).unwrap();
                // After a second loss the viewport can fill before either cursor is exhausted.
                let paginated = neighbor && saved.is_none();
                if paginated {
                    for page in &mut pages {
                        page["nextCursor"] = "older".into();
                    }
                }
                let empty = serde_json::json!({"data":[],"nextCursor":null});
                for sample in 0..if saved.is_some() { 1 } else { 3 } {
                    let extra = if paginated && sample == 2 { 2 } else { 0 };
                    for page in pages.iter().chain(std::iter::repeat_n(&empty, extra)) {
                        let command =
                            tokio::time::timeout(Duration::from_secs(/*secs*/ 5), commands.recv())
                                .await?
                                .unwrap();
                        command.response.send(Ok(Ok(page.clone()))).unwrap();
                    }
                }
                assert!(finish_cloud_phase(&mut app, &mut tui, &mut server).await?);
                release.await?.0.send(Ok(())).unwrap();
                assert!(!finish_cloud_phase(&mut app, &mut tui, &mut server).await?);
                assert!(!app.chat_widget.thread_stream_disconnected);
                while let Ok(event) = events.try_recv() {
                    assert!(!is_user_turn(&event));
                    boxed_future!(app.handle_event(&mut tui, &mut server, event)).await?;
                }
                let expected = if done { "Finished" } else { prefix };
                let rendered = app
                    .transcript_cells
                    .iter()
                    .filter_map(|c| c.copy_source())
                    .filter(|s| s.starts_with("Finish") || *s == "Later item");
                let mut replies = vec![expected];
                if neighbor {
                    replies.push("Later item");
                }
                assert_eq!(rendered.collect::<Vec<_>>(), replies);
                assert_eq!(
                    app.chat_widget.last_agent_markdown_text(),
                    replies.last().copied()
                );
                assert_eq!(app.chat_widget.composer_text_with_pending(), expected_draft);
                assert!(
                    !std::iter::from_fn(|| ops.try_recv().ok())
                        .any(|op| matches!(op, Op::UserTurn { .. }))
                );
            }
        } else if let Interrupted(Some(saved)) = case
            && !later
            && !timed
        {
            assert_eq!(
                store.turns[1].items.last().unwrap().payload,
                test_agent_message("live-reply", saved)
            );
            drop(store);
            let final_reply = test_agent_message("live-reply", "Finished remotely");
            app.enqueue_thread_notification(id, completed_item(id, "missed", final_reply))
                .await?;
            app.drain_outgoing_thread_events(/*reattached*/ None).await;
            drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
            let replies = app
                .transcript_cells
                .iter()
                .filter_map(|c| c.copy_source())
                .filter(|s| s.starts_with("Fin"));
            assert_eq!(replies.collect::<Vec<_>>(), ["Finished remotely"]);
            assert_eq!(
                app.chat_widget.last_agent_markdown_text(),
                Some("Finished remotely")
            );
        } else if matches!(case, Interrupted(Some(_))) {
            let last = store.turns[1].items.last().unwrap();
            assert_eq!(last.payload, test_agent_message("live-reply", expected));
            if offline {
                assert_eq!((last.started_at_ms, last.completed_at_ms), (Some(1), None));
            }
        } else {
            assert_eq!(store.turns, saved_turns);
        }
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn cloud_recovery_discards_a_reply_cut_short_by_steers() -> Result<()> {
    use crate::app::agents_overview::tests::overview_thread;
    use TurnStatus::*;
    use codex_app_server_client::CloudOperation;
    use itertools::Itertools;

    // (new live events, saved items). Reconnect again before receiving the stale suffix.
    let early: &[_] = &[(3, 1), (1, 3), (0, 3), (3, 4)];
    let offline: &[_] = &[(5, 4)];
    let missed_steers: &[_] = &[(4, 4)];
    for (phases, completed_at) in [
        (early, Some(2)),
        (offline, Some(2)),
        (offline, None),
        (missed_steers, Some(2)),
    ] {
        let reconnect_early = phases.len() > 1;
        let (mut app, mut events, mut ops) = make_test_app_with_channels().await;
        let id = ThreadId::new();
        let backend_id = crate::backend_id::BackendId::new();
        app.app_server_target = AppServerTarget::Cloud;
        app.local_settings.transcript_mode = crate::transcript_mode::TranscriptMode::Owned;
        app.bind_test_backend(backend_id);
        let session = test_thread_session(id, app.config.cwd.to_path_buf());
        app.enqueue_primary_thread_session(session, Vec::new())
            .await?;
        let (client, mut commands, _events) =
            codex_app_server_client::CloudClient::channel(/*capacity*/ 1);
        let client = codex_app_server_client::AppServerClient::Cloud(client);
        let mode = crate::ThreadParamsMode::Cloud;
        let mut server = AppServerSession::new(backend_id, client, mode);
        let mut tui = crate::tui::test_support::make_test_tui()?;
        tui.set_owned_screen(/*owned*/ reconnect_early)?;
        while events.try_recv().is_ok() {}
        let saved = [
            test_user_message("prompt", "Check the builds"),
            test_user_message("steer", "Only check Linux"),
            test_user_message("second", "Include timing"),
            test_agent_message("reply", "Linux passed"),
        ];
        // Also exercise a stream with a line already committed to terminal history.
        let fragment = if completed_at.is_none() {
            "Printed prefix\n\nThe build is"
        } else {
            "The build is"
        };
        // The newer answer can arrive without the two steer receipts.
        let next = if phases == missed_steers {
            &saved[3]
        } else {
            &saved[1]
        };
        let mut live = [
            turn_started_notification(id, "turn"),
            completed_item(id, "turn", saved[0].clone()),
            agent_message_delta_notification(id, "turn", "fragment", fragment),
            completed_item(id, "turn", next.clone()),
            completed_item(id, "turn", saved[2].clone()),
            // A buffered suffix must not revive the old reply during catch-up.
            agent_message_delta_notification(id, "turn", "fragment", " stale suffix"),
            agent_message_delta_notification(id, "turn", "reply", "Linux"),
        ]
        .into_iter();
        app.chat_widget.apply_external_edit("draft".into());
        let idle = ThreadStatus::Idle;
        let mut thread = overview_thread(id, /*parent_thread_id*/ None, "Current", idle);
        thread.cwd = app.config.cwd.clone().into();
        thread.history_mode = ThreadHistoryMode::Paginated;
        let response = serde_json::json!({
            "thread":thread, "model":"gpt-5.5", "modelProvider":thread.model_provider, "cwd":thread.cwd,
            "approvalPolicy":"never", "approvalsReviewer":"user", "sandbox":{"type":"readOnly"}
        });
        let older = test_turn("older", Completed, Vec::new());
        let long = test_user_message("old", &"Earlier check.\n".repeat(500));
        for &(events_to_send, saved_count) in phases {
            let expected = &saved[..saved_count];
            let done = saved_count == saved.len();
            let status = if done { Completed } else { InProgress };
            let advancing = saved_count == 3 && events_to_send > 0;
            let samples = if advancing || done { 3 } else { 1 };
            for event in live.by_ref().take(events_to_send) {
                let tick = completed_at.is_none()
                    && matches!(event, ServerNotification::AgentMessageDelta(_));
                app.enqueue_thread_notification(id, event).await?;
                if tick {
                    app.drain_outgoing_thread_events(/*reattached*/ None).await;
                    app.chat_widget.on_commit_tick();
                }
            }
            app.drain_outgoing_thread_events(/*reattached*/ None).await;
            drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
            if done && reconnect_early {
                assert!(!app.chat_widget.streamed_answers().contains_key("fragment"));
            }
            let row = |item| serde_json::json!({"turnId":"turn","item":item,"completedAtMs":completed_at});
            let mut rows = expected.iter().rev().map(row).collect_vec();
            disconnect_cloud_stream(&mut app, &server, id).await;
            let resume = commands.recv().await.unwrap();
            let CloudOperation::ResumeDisconnectedThread { release, .. } = resume.operation else {
                panic!("expected reattachment");
            };
            resume.response.send(Ok(Ok(response.clone()))).unwrap();
            let turn = test_turn("turn", status, Vec::new());
            let headers = serde_json::json!({"data":[turn,older]});
            let scoped = serde_json::json!({"data":rows});
            rows.push(serde_json::json!({"turnId":"older","item":long}));
            let page = serde_json::json!({"data":rows, "nextCursor":"more"});
            let pages = std::iter::repeat_n([headers, page], samples);
            let mut reads = pages.flatten().collect_vec();
            if advancing {
                // Cloud saves the second steer between the global and turn-scoped reads.
                reads[3] = serde_json::json!({"data": &rows[1..], "nextCursor":"more"});
                reads[1] = reads[3].clone();
                reads.insert(4, scoped.clone());
            }
            let extra = (advancing || !reconnect_early).then_some(scoped);
            let timeout = Duration::from_secs(/*secs*/ 5);
            for response in reads.into_iter().chain(extra) {
                let next = commands.recv();
                let read = tokio::time::timeout(timeout, next).await?.unwrap();
                read.response.send(Ok(Ok(response))).unwrap();
            }
            let install = finish_cloud_phase(&mut app, &mut tui, &mut server);
            assert!(tokio::time::timeout(timeout, install).await??);
            release.await?.0.send(Ok(())).unwrap();
            assert!(!finish_cloud_phase(&mut app, &mut tui, &mut server).await?);
            drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
            assert!(!app.chat_widget.thread_stream_disconnected);
            assert_eq!(app.chat_widget.composer_text_with_pending(), "draft");
            let mut sent = std::iter::from_fn(|| ops.try_recv().ok());
            assert!(!sent.any(|op| matches!(op, Op::UserTurn { .. })));
            if saved_count == 1 {
                assert!(app.chat_widget.streamed_answers().contains_key("fragment"));
                continue;
            }
            assert!(!app.chat_widget.streamed_answers().contains_key("fragment"));
            assert!(app.chat_widget.flushed_cloud_replies().next().is_none());
            let expected_reply = done.then_some("Linux passed");
            assert_eq!(app.chat_widget.last_agent_markdown_text(), expected_reply);
            let cells = app.transcript_cells.iter();
            assert!(cells.filter_map(|c| c.copy_source()).eq(expected_reply));
            let store = app.ensure_thread_channel(id).store.lock().await;
            assert!(store.turns[1].item_payloads().eq(expected));
        }
        assert!(app.scrollback_has_older_history);
        let render = |app: &App| {
            let cells = app.transcript_cells.iter();
            let lines = cells.flat_map(|cell| cell.display_lines(/*width*/ 120));
            lines.filter(|line| line.width() > 0).join(" | ")
        };
        insta::allow_duplicates! {
            insta::assert_snapshot!(render(&app), @"› Check the builds | › Only check Linux | › Include timing | • Linux passed");
        }
        if !tui.is_owned_screen() {
            app.flush_native_history(&mut tui);
            let queued = tui
                .pending_history_lines_for_test()
                .iter()
                .chain(&app.deferred_history_lines)
                .map(|row| row.line.to_string())
                .join("\n");
            assert_eq!(queued.contains("Printed prefix"), completed_at.is_none());
            assert!(queued.contains("Linux passed"), "{queued}");
            assert!(!queued.contains("The build is"), "{queued}");
        }

        let earlier = test_agent_message("fragment", "First answer");
        app.enqueue_thread_notification(id, completed_item(id, "turn", earlier))
            .await?;
        app.drain_outgoing_thread_events(/*reattached*/ None).await;
        drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
        insta::allow_duplicates! {
            insta::assert_snapshot!(render(&app), @"› Check the builds | • First answer | › Only check Linux | › Include timing | • Linux passed");
        }
        assert_eq!(
            app.chat_widget.last_agent_markdown_text(),
            Some("Linux passed")
        );
    }
    Ok(())
}

fn question_item(id: ThreadId, request: &str) -> ServerNotification {
    let mut item = test_agent_message(request, "Which way?");
    if let ThreadItemPayload::AgentMessage { questions, .. } = &mut item {
        *questions = Some(vec![codex_app_server_protocol::AsyncUserInputQuestion {
            title: "Which way?".into(),
            options: None,
        }]);
    }
    completed_item(id, "current", item)
}

fn start_question_draft(chat: &mut crate::chatwidget::ChatWidget, id: ThreadId) {
    chat.handle_server_notification(
        turn_started_notification(id, "current"),
        /*replay_kind*/ None,
    );
    chat.apply_external_edit("main draft".into());
    for request in ["started", "untouched"] {
        chat.handle_server_notification(question_item(id, request), /*replay_kind*/ None);
    }
    chat.handle_key_event(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT));
    chat.handle_paste("North".into());
}

#[tokio::test]
async fn cloud_question_draft_survives_a_partial_preload_until_its_outcome_arrives() {
    let mut app = make_test_app().await;
    let id = ThreadId::new();
    app.configure_test_session(test_thread_session(id, test_path_buf("/tmp/project")));
    let chat = &mut app.chat_widget;
    start_question_draft(chat, id);
    chat.thread_params_mode = crate::ThreadParamsMode::Cloud;
    chat.begin_cloud_connection(id, /*thread_name*/ None);
    let mut store = ThreadEventStore::new(THREAD_EVENT_CHANNEL_CAPACITY);
    store.set_session(
        test_thread_session(id, test_path_buf("/tmp/project")),
        vec![test_turn("older", TurnStatus::Completed, vec![])],
    );
    app.replay_thread_snapshot(store.snapshot(), /*resume_restored_queue*/ false);
    let chat = &mut app.chat_widget;
    chat.finish_cloud_connection(id);
    chat.handle_key_event(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT));
    assert!(render_bottom_popup(chat, /*width*/ 80).contains("North"));
    chat.handle_server_notification(
        turn_completed_notification(id, "current", TurnStatus::Interrupted),
        /*replay_kind*/ None,
    );
    assert!(!chat.needs_question_answer_history());
    assert_eq!(chat.composer_text_with_pending(), "main draft");
}

#[tokio::test]
async fn replayed_start_and_question_cannot_reopen_a_settled_turn() {
    let interrupted = Turn {
        items_view: codex_app_server_protocol::TurnItemsView::NotLoaded,
        ..test_turn("current", TurnStatus::Interrupted, vec![])
    };
    for turns in [
        vec![test_turn("current", TurnStatus::Failed, vec![])],
        vec![interrupted.clone()],
        vec![
            interrupted,
            test_turn("newer", TurnStatus::InProgress, vec![]),
        ],
    ] {
        let mut app = make_test_app().await;
        let id = ThreadId::new();
        app.configure_test_session(test_thread_session(id, test_path_buf("/tmp/project")));
        start_question_draft(&mut app.chat_widget, id);
        // Restore an idle widget with a retained draft; a stale start must not restart it.
        app.chat_widget.handle_server_notification(
            turn_completed_notification(id, "current", TurnStatus::Completed),
            /*replay_kind*/ None,
        );
        let mut store = ThreadEventStore::new(THREAD_EVENT_CHANNEL_CAPACITY);
        store.input_state = app.chat_widget.capture_thread_input_state();
        let newer = turns.len() > 1;
        store.set_turns(turns);
        store.push_notification(turn_started_notification(id, "current"));
        store.push_notification(question_item(id, "late"));
        app.chat_widget = make_chatwidget_manual_with_sender().await.0;
        app.replay_thread_snapshot(store.snapshot(), /*resume_restored_queue*/ false);
        assert!(!app.chat_widget.needs_question_answer_history());
        assert_eq!(app.chat_widget.is_agent_turn_running(), newer);
        assert_eq!(app.chat_widget.last_turn_id(), newer.then_some("newer"));
    }
}

#[tokio::test]
async fn superseded_question_draft_still_suppresses_a_replayed_skip() {
    let mut app = make_test_app().await;
    let id = ThreadId::new();
    app.configure_test_session(test_thread_session(id, test_path_buf("/tmp/project")));
    let chat = &mut app.chat_widget;
    chat.handle_server_notification(question_item(id, "skipped"), /*replay_kind*/ None);
    chat.handle_key_event(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT));
    chat.handle_key_event(KeyEvent::new(KeyCode::Char(']'), KeyModifiers::CONTROL));
    assert!(!chat.needs_question_answer_history());
    start_question_draft(chat, id);
    let mut store = ThreadEventStore::new(THREAD_EVENT_CHANNEL_CAPACITY);
    store.input_state = chat.capture_thread_input_state();
    store.push_notification(question_item(id, "skipped"));
    store.push_notification(turn_started_notification(id, "newer"));
    app.chat_widget = make_chatwidget_manual_with_sender().await.0;
    app.replay_thread_snapshot(store.snapshot(), /*resume_restored_queue*/ false);
    assert!(!app.chat_widget.needs_question_answer_history());
    app.chat_widget
        .handle_server_notification(question_item(id, "skipped"), /*replay_kind*/ None);
    assert!(!app.chat_widget.needs_question_answer_history());
}

#[tokio::test]
async fn question_replay_keeps_drafts_only_for_the_same_successful_turn() {
    for (turn, status) in [
        ("current", TurnStatus::Completed),
        ("current", TurnStatus::Failed),
        ("current", TurnStatus::Interrupted),
        ("newer", TurnStatus::Completed),
    ] {
        for cloud in [false, true] {
            let (mut app, _events, mut ops) = make_test_app_with_channels().await;
            let id = ThreadId::new();
            app.configure_test_session(test_thread_session(id, test_path_buf("/tmp/project")));
            let chat = &mut app.chat_widget;
            start_question_draft(chat, id);
            let mut store = ThreadEventStore::new(THREAD_EVENT_CHANNEL_CAPACITY);
            if cloud {
                chat.thread_params_mode = crate::ThreadParamsMode::Cloud;
                chat.begin_cloud_connection(id, /*thread_name*/ None);
                store.set_turns(vec![Turn {
                    started_at: Some(0),
                    ..test_turn("current", TurnStatus::InProgress, vec![])
                }]);
            } else {
                // The saved panel already survived completion. Older events must not expire it.
                chat.handle_server_notification(
                    turn_completed_notification(id, "current", TurnStatus::Completed),
                    /*replay_kind*/ None,
                );
                store.input_state = chat.capture_thread_input_state();
                let (widget, _tx, _rx, new_ops) = make_chatwidget_manual_with_sender().await;
                app.chat_widget = widget;
                ops = new_ops;
                // A bounded buffer can retain only the completion after evicting the start.
                if turn == "newer" {
                    store.push_notification(turn_started_notification(id, "older"));
                    store.push_notification(question_item(id, "during-switch"));
                } else if status == TurnStatus::Completed {
                    store.set_turns(vec![test_turn("older", TurnStatus::Completed, vec![])]);
                }
            }
            let keep = turn == "current" && status == TurnStatus::Completed;
            // Even without its start event, an explicitly later turn supersedes the draft.
            let mut completion = turn_completed_notification(id, turn, status.clone());
            if turn == "newer"
                && let ServerNotification::TurnCompleted(done) = &mut completion
            {
                done.turn.started_at = Some(1);
            }
            store.push_notification(completion);
            app.replay_thread_snapshot(store.snapshot(), /*resume_restored_queue*/ false);
            let chat = &mut app.chat_widget;
            if cloud {
                // The connection handoff collapses the panel. Reopen it to check the draft.
                chat.finish_cloud_connection(id);
                chat.handle_key_event(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT));
            }
            let panel = render_bottom_popup(chat, /*width*/ 80);
            assert_eq!(chat.needs_question_answer_history(), keep);
            assert!(!panel.contains("1 of 2"), "{panel}");
            assert_eq!(
                panel.contains("North"),
                keep,
                "cloud={cloud} {status:?} {turn} {panel}"
            );
            assert_eq!(chat.composer_text_with_pending(), "main draft");
            assert!(
                !std::iter::from_fn(|| ops.try_recv().ok())
                    .any(|op| matches!(op, Op::UserTurn { .. }))
            );
        }
    }
}

#[tokio::test]
async fn cloud_async_question_reply_uses_cloud_admission() -> Result<()> {
    use codex_app_server_client::CloudOperation;
    use codex_app_server_client::CloudUserMessageReceipt;
    use codex_app_server_protocol::AsyncUserInputQuestion;
    use codex_app_server_protocol::ItemCompletedNotification;
    use codex_context_fragments::AnsweredQuestion;
    use codex_context_fragments::ContextualUserFragment;
    use codex_protocol_test_support::ContentItemTestExt;

    let title = "Which region?";
    let answer = "Europe";
    let question_id = serde_json::json!(["request_user_input_async", "question", 0]).to_string();
    let input = vec![UserInput::Text {
        text: AnsweredQuestion::new(&question_id, title, answer)
            .render()
            .expect_text(),
        text_elements: Vec::new(),
    }];

    let reply = |id: &str| test_agent_message(id, &format!("Completed {id}"));
    let prompt = |id: &str, client: &str, text: String| ThreadItemPayload::UserMessage {
        id: id.into(),
        client_id: Some(client.into()),
        content: vec![UserInput::Text {
            text,
            text_elements: vec![],
        }],
    };
    let items = vec![
        reply("first"),
        reply("middle"),
        reply("latest"),
        prompt("confirmed-prompt", "this-client", "follow up".into()),
    ];
    let prior = test_turn("earlier", TurnStatus::Completed, items);
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Pages {
        Legacy,
        Short,
        NativeCursor,
        OfflineReplies,
        TerminalOfflineReplies,
        TurnCursor,
        OwnedCursor,
        MissingTurn,
        RepeatedTurn,
        EndlessTurns,
    }
    use Pages::*;
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum CatchUpAnswer {
        NoQuestion,
        RemoteAnswer,
        ReviewLocalAnswer,
        MissingReceipt,
        HistoryReceipt,
    }
    use CatchUpAnswer::*;
    for (admission_rejected, gap, pages, catch_up_answer) in [
        (None, None, Legacy, NoQuestion),
        (None, None, Legacy, RemoteAnswer),
        (None, None, Legacy, ReviewLocalAnswer),
        (None, Some("confirmed-prompt"), Legacy, NoQuestion),
        (None, None, Short, NoQuestion),
        (None, None, NativeCursor, NoQuestion),
        (None, None, OfflineReplies, NoQuestion),
        (None, None, TerminalOfflineReplies, NoQuestion),
        (None, Some("middle"), OfflineReplies, NoQuestion),
        (None, None, TurnCursor, NoQuestion),
        (None, Some("middle"), OwnedCursor, NoQuestion),
        (None, None, OwnedCursor, RemoteAnswer),
        (None, None, OwnedCursor, MissingReceipt),
        (None, None, OwnedCursor, HistoryReceipt),
        (None, None, MissingTurn, NoQuestion),
        (None, None, RepeatedTurn, NoQuestion),
        (None, None, EndlessTurns, NoQuestion),
        (Some(false), None, Legacy, NoQuestion),
        (Some(true), None, Legacy, NoQuestion),
    ] {
        let late_answer = catch_up_answer != NoQuestion;
        let (mut app, mut app_events, mut ops) = make_test_app_with_channels().await;
        let metrics = Collector::new();
        app.statusline_metrics = metrics.metrics();
        app.local_settings.transcript_mode = crate::transcript_mode::TranscriptMode::Owned;
        let native = matches!(pages, NativeCursor | TurnCursor);
        let malformed = matches!(pages, MissingTurn | RepeatedTurn | EndlessTurns);
        let offline = matches!(pages, OfflineReplies | TerminalOfflineReplies);
        if native || pages == TerminalOfflineReplies {
            app.local_settings.transcript_mode = crate::transcript_mode::TranscriptMode::Terminal;
            app.local_settings.tui.terminal_resize_reflow_max_rows = Some(2);
        }
        let id = ThreadId::new();
        let parent = ThreadId::new();
        let mut session = test_thread_session(id, app.config.cwd.to_path_buf());
        session.forked_from_id = Some(parent);
        session.fork_parent_title = Some("Known parent".into());
        app.enqueue_primary_thread_session(session, vec![prior.clone()])
            .await?;
        if admission_rejected.is_some() {
            let store = &app.ensure_thread_channel(id).store;
            store.lock().await.set_active_turn_id("active".into());
        }
        let check_drafts =
            admission_rejected.is_none() && gap.is_none() && pages == Legacy && !late_answer;
        let chat = &mut app.chat_widget;
        if admission_rejected.is_some() || check_drafts {
            chat.handle_server_notification(
                turn_started_notification(id, "active"),
                check_drafts.then_some(crate::chatwidget::ReplayKind::ResumeInitialMessages),
            );
        }
        let question = |title: &str| AsyncUserInputQuestion {
            title: title.into(),
            options: None,
        };
        let questions = vec![question(title)];
        chat.handle_server_notification(
            ServerNotification::ItemCompleted(ItemCompletedNotification::new(
                id.to_string(),
                "active".into(),
                ThreadItemPayload::AgentMessage {
                    file_environment: None,
                    moderation: None,
                    id: "question".into(),
                    text: title.into(),
                    phase: None,
                    memory_citation: None,
                    delivery: None,
                    questions: Some(questions),
                    intelligent_ui: None,
                },
                /*started_at_ms*/ None,
                /*completed_at_ms*/ 1,
            )),
            /*replay_kind*/ None,
        );
        let (client, mut commands, backend_events) =
            codex_app_server_client::CloudClient::channel(/*capacity*/ 1);
        let mut server = AppServerSession::new(
            crate::backend_id::BackendId::new(),
            codex_app_server_client::AppServerClient::Cloud(client),
            crate::ThreadParamsMode::Cloud,
        );
        let Some(rejected) = admission_rejected else {
            app.app_server_target = AppServerTarget::Cloud;
            assert!(!app.chat_widget.is_user_turn_pending_or_running());
            disconnect_cloud_stream(&mut app, &server, id).await;
            let mut tui = crate::tui::test_support::make_test_tui()?;
            app.handle_event(&mut tui, &mut server, AppEvent::OpenResumePicker)
                .await?;
            assert!(std::mem::take(&mut app.pending_open_resume_picker));
            let command = commands.recv().await.unwrap();
            let CloudOperation::ResumeDisconnectedThread {
                thread_id,
                require_history,
                release,
                ..
            } = command.operation
            else {
                panic!("an idle open question requires recovery");
            };
            assert_eq!(thread_id, id.to_string());
            assert!(require_history);
            let answer_locally = |app: &mut App| {
                let chat = &mut app.chat_widget;
                chat.handle_key_event(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT));
                chat.handle_paste("local".into());
                chat.handle_key_event(KeyCode::Enter.into());
                assert_eq!(chat.queued_user_message_texts().len(), 1);
            };
            answer_locally(&mut app);
            if check_drafts {
                let chat = &mut app.chat_widget;
                // Later questions keep their own drafts while the submitted batch awaits a receipt.
                let mut notes = reply("notes");
                if let ThreadItemPayload::AgentMessage { questions, .. } = &mut notes {
                    *questions = Some(vec![question("First note?"), question("Second note?")]);
                }
                chat.handle_server_notification(
                    completed_item(id, "active", notes),
                    /*replay_kind*/ None,
                );
                chat.handle_key_event(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT));
                chat.handle_paste("typed first".into());
                chat.handle_key_event(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT));
                chat.handle_paste("typed second".into());
                for _ in 0..2 {
                    chat.handle_key_event(KeyEvent::new(KeyCode::Down, KeyModifiers::ALT));
                }
            }
            let reconnected = AppServerEvent::ThreadStreamReconnected(id.to_string());
            app.handle_app_server_event(&server, reconnected).await;
            assert!(app.chat_widget.thread_stream_disconnected);
            use crate::app::agents_overview::tests::overview_thread;
            let parent_thread_id = None;
            let mut thread = overview_thread(id, parent_thread_id, "Original", ThreadStatus::Idle);
            thread.cwd = app.config.cwd.clone().into();
            thread.forked_from_id = Some(parent.to_string());
            if pages != Legacy {
                thread.history_mode = ThreadHistoryMode::Paginated;
            }
            let mut history = prior.clone();
            let revision = &mut history.items[0];
            revision.started_at_ms = Some(1);
            revision.payload = test_agent_message("first", "Unfinished revision");
            history.items.retain(|item| Some(item.id()) != gap);
            app.chat_widget
                .apply_external_edit("Keep this draft".into());
            let mut rows: Vec<_> = history.items.iter().rev().map(|item| {
                serde_json::json!({"turnId": history.id, "item": item, "outputDeferred": false})
            }).collect();
            // Older clients can settle the whole source message.
            let key = question_id.as_str();
            let remote_id = if check_drafts { "question" } else { key };
            let remote = AnsweredQuestion::new(remote_id, title, "remote")
                .render()
                .expect_text();
            let remote_answer = prompt("remote-answer", "other-client", remote);
            thread.turns = vec![
                history,
                test_turn("active", TurnStatus::Completed, vec![remote_answer.clone()]),
            ];
            if late_answer && pages == Legacy {
                let mut new = reply("offline-question");
                if let ThreadItemPayload::AgentMessage { questions, .. } = &mut new {
                    *questions = Some(vec![question("Offline question?")]);
                }
                let offline = test_turn("offline", TurnStatus::InProgress, vec![new]);
                thread.turns.push(offline);
            }
            if offline {
                // Fill the first viewport with unseen activity. The next page contains
                // the saved replies, optionally with a genuine hole in the middle.
                let missed = test_agent_message("missed", &"offline reply\n\n".repeat(500));
                rows.insert(0, serde_json::json!({"turnId":"active","item":missed}));
            }
            if pages == Short || offline || native || malformed {
                rows.insert(
                    0,
                    serde_json::json!({"turnId":"active","item":remote_answer}),
                );
            }
            let mut cached = thread.clone();
            if pages == Legacy {
                cached.turns = vec![test_turn("stale-cache", TurnStatus::Completed, Vec::new())];
            }
            let response = serde_json::json!({
                "thread": cached, "model": "gpt-5.5", "modelProvider": thread.model_provider,
                "cwd": thread.cwd, "approvalPolicy": "never", "approvalsReviewer": "user",
                "sandbox": {"type":"readOnly"}
            });
            command.response.send(Ok(Ok(response))).unwrap();
            let mut attempt = app.reconnect.cloud_resume.take().unwrap();
            let mut page = 0;
            let mut checks = 0;
            let outcome = loop {
                tokio::select! {
                    outcome = &mut attempt.task => break outcome?,
                    Some(command) = commands.recv() => {
                        let CloudOperation::Request(request) = command.operation else { panic!("expected a history read") };
                        let response = match *request {
                            ClientRequest::ThreadRead { params, .. } => {
                                assert!(params.include_turns);
                                serde_json::json!({"thread": thread})
                            }
                            ClientRequest::ThreadItemsList { params, .. } => {
                                page += 1;
                                if params.cursor.is_none() {
                                    checks += 1;
                                    if checks == 2 && catch_up_answer == HistoryReceipt {
                                        rows.insert(0, serde_json::json!({"turnId":"active","item":remote_answer}));
                                    }
                                }
                                let (data, more) = match (offline, params.cursor.is_none()) {
                                    (true, true) => (&rows[..2], true),
                                    (true, false) => (&rows[2..], false),
                                    (_, first) => (
                                        if first { rows.as_slice() } else { &[] },
                                        !matches!(pages, Short | TurnCursor),
                                    ),
                                };
                                serde_json::json!({"data":data,"nextCursor":more.then(|| page.to_string())})
                            }
                            ClientRequest::ThreadTurnsList { params, .. } => {
                                let mut turns = vec![
                                    test_turn("earlier", TurnStatus::Completed, Vec::new()),
                                ];
                                if late_answer || pages == Short || offline || native {
                                    turns.insert(0, test_turn("active", TurnStatus::Completed, Vec::new()));
                                }
                                let index = params.cursor.as_deref().unwrap_or("0").parse::<usize>().unwrap();
                                assert!(pages != EndlessTurns || index <= 4, "unbounded metadata scan");
                                let next = match pages {
                                    Short | OwnedCursor if gap.is_none() => {
                                        // Cross itemless turns with and without an older item cursor.
                                        for i in 0..8 {
                                            turns.insert(/*index*/ 1, test_turn(&format!("gap-{i}"), TurnStatus::Completed, vec![]));
                                        }
                                        let end = (index + params.limit.unwrap() as usize).min(turns.len());
                                        let next = (end < turns.len()).then_some(end);
                                        turns = turns.drain(index..end).collect();
                                        next
                                    }
                                    EndlessTurns => Some(index + 1),
                                    RepeatedTurn | TurnCursor => Some(1),
                                    _ => None,
                                }.map(|n| n.to_string());
                                serde_json::json!({"data":turns,"nextCursor":next})
                            }
                            _ => panic!("unexpected request during recovery"),
                        };
                        command.response.send(Ok(Ok(response))).unwrap();
                    }
                }
            };
            if native {
                let mut area = tui.terminal.viewport_area;
                area.y = 4;
                tui.terminal.set_viewport_area(area);
            }
            app.finish_cloud_resume(&mut tui, &mut server, attempt, outcome)
                .await?;
            if let Ok((ack, _)) = release.await {
                assert!(!malformed, "malformed history must not install");
                ack.send(Ok(())).unwrap();
                let mut attempt = app.reconnect.cloud_resume.take().unwrap();
                let outcome = (&mut attempt.task).await?;
                let finish = app.finish_cloud_resume(&mut tui, &mut server, attempt, outcome);
                drive_automatic_recovery(finish, &mut commands).await?;
                if late_answer {
                    let held = |chat: &mut crate::chatwidget::ChatWidget| {
                        chat.capture_thread_input_state().unwrap().recovered_answers
                    };
                    assert!(app.chat_widget.thread_stream_disconnected);
                    if catch_up_answer == HistoryReceipt {
                        assert_eq!(checks, 2);
                        assert!(!held(&mut app.chat_widget));
                        assert!(app.chat_widget.queued_user_message_texts().is_empty());
                        assert_eq!(
                            app.chat_widget.composer_text_with_pending(),
                            "Keep this draft"
                        );
                    } else if catch_up_answer == MissingReceipt {
                        assert_eq!(checks, 2);
                        // Another client answered before Attach. Neither the partial page nor
                        // the live stream contains its receipt.
                        assert!(held(&mut app.chat_widget));
                    } else if catch_up_answer == RemoteAnswer {
                        let receipt = if pages == Legacy {
                            assert!(!held(&mut app.chat_widget));
                            assert!(app.chat_widget.needs_question_answer_history());
                            answer_locally(&mut app);
                            assert!(held(&mut app.chat_widget));
                            let text = AnsweredQuestion::new(
                                r#"["request_user_input_async","offline-question",0]"#,
                                "Offline question?",
                                "remote",
                            )
                            .render()
                            .expect_text();
                            completed_item(id, "offline", prompt("late", "other", text))
                        } else {
                            // The bounded page omitted the original answer. Its live receipt clears the queue.
                            assert!(held(&mut app.chat_widget));
                            completed_item(id, "active", remote_answer)
                        };
                        let notification = AppServerEvent::ServerNotification(receipt.into());
                        backend_events.send(notification).unwrap();
                        let receipt = server.next_event().await.unwrap();
                        app.handle_app_server_event(&server, receipt.event).await;
                        app.drain_outgoing_thread_events(/*reattached*/ None).await;
                        assert!(!held(&mut app.chat_widget));
                        assert!(app.chat_widget.queued_user_message_texts().is_empty());
                    } else {
                        assert!(!held(&mut app.chat_widget));
                        assert!(app.chat_widget.needs_question_answer_history());
                        answer_locally(&mut app);
                        assert!(held(&mut app.chat_widget));
                        app.chat_widget
                            .apply_external_edit("queued follow-up".into());
                        app.chat_widget.handle_key_event(KeyCode::Enter.into());
                        app.chat_widget
                            .apply_external_edit("Keep this draft".into());
                        app.enqueue_thread_notification(
                            id,
                            turn_completed_notification(id, "offline", TurnStatus::Completed),
                        )
                        .await?;
                        assert!(
                            !std::iter::from_fn(|| app_events.try_recv().ok())
                                .any(|event| is_user_turn(&event))
                        );
                        assert!(
                            !std::iter::from_fn(|| ops.try_recv().ok())
                                .any(|op| matches!(op, Op::UserTurn { .. }))
                        );
                    }
                }
                let marker = AppServerEvent::ThreadStreamReconnected(id.to_string());
                app.handle_app_server_event(&server, marker).await;
                if catch_up_answer == MissingReceipt {
                    let input = app.chat_widget.capture_thread_input_state().unwrap();
                    assert!(!input.recovered_answers);
                    insta::assert_snapshot!(app.chat_widget.composer_text_with_pending(), @r"
                    Keep this draft

                    > Which region?

                    local
                    ");
                }
            }
            if check_drafts {
                let chat = &mut app.chat_widget;
                assert_eq!(chat.composer_text_with_pending(), "Keep this draft");
                for text in ["typed first", "typed second"] {
                    chat.handle_key_event(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT));
                    let panel = render_bottom_popup(chat, /*width*/ 80);
                    assert!(panel.contains(text), "missing {text} in {panel}");
                }
                chat.handle_key_event(KeyCode::Esc.into());
            }
            assert!(!app.pending_open_resume_picker);
            let events: Vec<_> = std::iter::from_fn(|| app_events.try_recv().ok()).collect();
            if native {
                assert_eq!(tui.terminal.viewport_area.y, 4);
            }
            let failed = native || malformed || gap.is_some();
            assert_eq!(app.chat_widget.thread_stream_disconnected, failed);
            let queued = app.chat_widget.queued_user_message_texts();
            assert_eq!(queued.len(), usize::from(failed));
            if failed {
                let error = events
                    .iter()
                    .rev()
                    .find_map(|event| match event {
                        AppEvent::InsertHistoryCell(cell) => {
                            Some(cell.display_lines(/*width*/ 120))
                        }
                        _ => None,
                    })
                    .unwrap();
                insta::allow_duplicates! {
                    insta::assert_snapshot!(format!("{}\nComposer: {}", lines_to_single_string(&error), app.chat_widget.composer_text_with_pending()), @"
                    ■ Cloud conversation history is unavailable. Sending is paused and your draft is saved here.
                    Composer: Keep this draft
                    ");
                }
            } else {
                let store = app.ensure_thread_channel(id).store.lock().await;
                let mut expected = prior.clone();
                if pages != Legacy {
                    expected.items_view = codex_app_server_protocol::TurnItemsView::Summary;
                }
                assert_eq!(store.turns[0], expected);
                if offline {
                    assert_eq!(store.turns.len(), 2);
                    let recovered = store.turns[1]
                        .items
                        .iter()
                        .map(codex_app_server_protocol::ThreadItem::id)
                        .collect::<Vec<_>>();
                    assert_eq!(recovered, ["missed", "remote-answer"]);
                }
                let title = &store.session.as_ref().unwrap().fork_parent_title;
                assert_eq!(title.as_deref(), Some("Known parent"));
            }
            if catch_up_answer == ReviewLocalAnswer {
                let user_turns = std::iter::from_fn(|| ops.try_recv().ok())
                    .chain(events.into_iter().filter_map(|event| match event {
                        AppEvent::CodexOp(op) | AppEvent::SubmitThreadOp { op, .. } => Some(op),
                        _ => None,
                    }))
                    .filter_map(|op| match op {
                        Op::UserTurn { items, .. } => Some(items),
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                assert_eq!(
                    user_turns,
                    [vec![UserInput::Text {
                        text: "queued follow-up".into(),
                        text_elements: Vec::new(),
                    }]]
                );
                insta::assert_snapshot!(app.chat_widget.composer_text_with_pending(), @r"
                Keep this draft

                > Offline question?

                local
                ");
            } else {
                assert!(
                    !std::iter::from_fn(|| ops.try_recv().ok())
                        .any(|op| matches!(op, Op::UserTurn { .. }))
                );
                assert!(!events.iter().any(is_user_turn));
            }
            if check_drafts {
                for event in [
                    turn_completed_notification(id, "active", TurnStatus::Completed),
                    turn_started_notification(id, "new-after-recovery"),
                ] {
                    app.enqueue_thread_notification(id, event).await?;
                }
                assert!(
                    matches!(app.pop_active_thread_event(), Some(ThreadBufferedEvent::Notification(event))
                    if matches!(event.as_ref(), ServerNotification::TurnStarted(event) if event.turn.id == "new-after-recovery"))
                );
                assert!(!app.has_queued_thread_events());
            }
            continue;
        };
        chat.handle_key_event(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT));
        chat.handle_paste(answer.into());
        chat.handle_key_event(KeyEvent::from(KeyCode::Enter));
        let op = next_user_turn_op(&mut ops);
        let Op::UserTurn {
            client_user_message_id,
            ..
        } = &op
        else {
            unreachable!();
        };
        let expected_id = client_user_message_id.clone();
        let (result, ()) = tokio::join!(app.submit_thread_op(&mut server, id, op), async {
            let command = commands.recv().await.unwrap();
            let CloudOperation::SubmitUserMessage(params) = command.operation else {
                panic!("a Cloud question reply should use native start-or-steer admission");
            };
            assert_eq!(params.thread_id, id.to_string());
            assert_eq!(params.client_user_message_id, Some(expected_id));
            assert_eq!(params.input, input);
            let receipt = if rejected {
                Err(JSONRPCErrorError {
                    code: -32602,
                    message: "reply stream closed before submission".into(),
                    data: None,
                })
            } else {
                let turn = test_turn("active", TurnStatus::InProgress, Vec::new());
                Ok(serde_json::to_value(CloudUserMessageReceipt::Steered(turn)).unwrap())
            };
            command.response.send(Ok(receipt)).unwrap();
        });
        result?;
        assert!(metrics.snapshot().is_empty());
        let composer = app.chat_widget.composer_text_with_pending();
        if rejected {
            insta::assert_snapshot!(composer, @r"
            > Which region?

            Europe
            ");
        } else {
            assert_eq!(composer, "");
        }
        assert!(commands.try_recv().is_err());
    }
    Ok(())
}

fn text_input(text: &str) -> Vec<UserInput> {
    vec![UserInput::Text {
        text: text.into(),
        text_elements: vec![],
    }]
}

async fn finish_cloud_phase(
    app: &mut App,
    tui: &mut tui::Tui,
    server: &mut AppServerSession,
) -> Result<bool> {
    let mut attempt = app.reconnect.cloud_resume.take().unwrap();
    let outcome = (&mut attempt.task).await?;
    let installing = matches!(&outcome, Ok((_, Some(_))));
    let installed = (attempt.installing() && outcome.is_ok()).then_some(attempt.thread_id);
    app.finish_cloud_resume(tui, server, attempt, outcome)
        .await?;
    if let Some(id) = installed {
        let marker = AppServerEvent::ThreadStreamReconnected(id.to_string());
        app.handle_app_server_event(server, marker).await;
    }
    Ok(installing)
}

fn cloud_stream_loss(thread_id: ThreadId, will_retry: bool) -> AppServerEvent {
    let error = serde_json::from_value(serde_json::json!({
        "threadId": thread_id.to_string(), "turnId": "", "willRetry": will_retry,
        "error": { "message": "Cloud stream ended. Reopen the conversation to reconnect." }
    }))
    .unwrap();
    AppServerEvent::ThreadStreamDisconnected(Box::new(error))
}

#[tokio::test]
async fn cloud_startup_prompt_retries_before_queued_input_after_attachment_loss() -> Result<()> {
    use codex_app_server_client::CloudOperation;

    for will_retry in [true, false] {
        let (mut app, _events, mut ops) = make_test_app_with_channels().await;
        let id = ThreadId::new();
        app.enqueue_primary_thread_session(
            test_thread_session(id, app.config.cwd.to_path_buf()),
            Vec::new(),
        )
        .await?;
        app.chat_widget.initial_user_message = Some("initial".into());
        app.chat_widget
            .dispatch_initial_user_message(/*queue*/ false);
        let original = next_user_turn_op(&mut ops);
        app.chat_widget.apply_external_edit("follow-up".into());
        app.chat_widget.handle_key_event(KeyCode::Enter.into());
        app.chat_widget.apply_external_edit("draft".into());
        let (client, mut commands, events) =
            codex_app_server_client::CloudClient::channel(/*capacity*/ 1);
        let mut server = AppServerSession::new(
            crate::backend_id::BackendId::new(),
            codex_app_server_client::AppServerClient::Cloud(client),
            crate::ThreadParamsMode::Cloud,
        );

        let (result, ()) = tokio::join!(
            app.submit_thread_op(&mut server, id, original.clone()),
            async {
                let command = commands.recv().await.unwrap();
                assert!(matches!(command.operation, CloudOperation::Request(request)
                if matches!(*request, ClientRequest::TurnStart { .. })));
                events.send(cloud_stream_loss(id, will_retry)).unwrap();
                command
                    .response
                    .send(Ok(Err(JSONRPCErrorError {
                        code: -32602,
                        message: "Attachment lost before admission".into(),
                        data: Some(serde_json::json!("missingReplyAttachment")),
                    })))
                    .unwrap();
            }
        );
        result?;
        assert_eq!(
            app.chat_widget.queued_user_message_texts(),
            ["initial", "follow-up"]
        );
        assert!(app.chat_widget.thread_stream_disconnected);
        assert!(!app.chat_widget.maybe_send_next_queued_input());

        assert!(
            !app.chat_widget
                .capture_thread_input_state()
                .unwrap()
                .has_unconfirmed_messages()
        );
        if !will_retry {
            assert!(app.reconnect.cloud_resume.is_none());
            assert_eq!(app.chat_widget.composer_text_with_pending(), "draft");
            continue;
        }

        drop(app.reconnect.cloud_resume.take());
        app.chat_widget.reconcile_cloud_input(&[]);
        app.handle_app_server_event(
            &server,
            AppServerEvent::ThreadStreamReconnected(id.to_string()),
        )
        .await;
        assert_eq!(next_user_turn_op(&mut ops), original);
        assert_eq!(app.chat_widget.queued_user_message_texts(), ["follow-up"]);
        assert_eq!(app.chat_widget.composer_text_with_pending(), "draft");
        assert!(!app.chat_widget.maybe_send_next_queued_input());
    }
    Ok(())
}

#[tokio::test]
async fn cloud_startup_loss_holds_input_and_preserves_event_order() -> Result<()> {
    use crate::app::agents_overview::tests::overview_thread;
    use codex_app_server_client::CloudOperation;
    use codex_app_server_protocol::ThreadStatus::Idle;
    enum Recovery {
        Unavailable,
        AlreadyIdle,
        LostReply,
        LateDelta,
        MissingReply,
        HeaderOnly,
        NewerTurn,
        NewerTurnBeforeFirstItem,
        ReturnAfterNewerTurn,
        ProbeDenied,
    }
    use Recovery::*;
    for (case, editing) in [
        Unavailable,
        AlreadyIdle,
        LostReply,
        LateDelta,
        MissingReply,
        HeaderOnly,
        NewerTurn,
        NewerTurnBeforeFirstItem,
        ReturnAfterNewerTurn,
        ProbeDenied,
    ]
    .into_iter()
    .map(|case| (case, false))
    .chain([(HeaderOnly, true), (LostReply, true)])
    {
        let will_retry = !matches!(case, Unavailable);
        let stale = !matches!(case, Unavailable | AlreadyIdle);
        let (mut app, mut events, mut ops) = make_test_app_with_channels().await;
        let id = ThreadId::new();
        app.app_server_target = AppServerTarget::Cloud;
        app.pending_startup_thread_start = true;
        set_test_initial_prompt(&mut app, "initial".into());
        assert!(app.chat_widget.queue_user_message_with_options(
            "follow-up".into(),
            crate::bottom_pane::QueuedInputAction::Plain,
            Vec::new(),
        ));
        let (client, mut commands, server_events) =
            codex_app_server_client::CloudClient::channel(/*capacity*/ 1);
        let mut server = AppServerSession::new(
            crate::backend_id::BackendId::new(),
            codex_app_server_client::AppServerClient::Cloud(client),
            crate::ThreadParamsMode::Cloud,
        );
        if !will_retry {
            app.startup_events
                .push_back(ThreadBufferedEvent::Notification(Box::new(
                    turn_started_notification(id, "interrupted"),
                )));
        }
        if stale {
            app.handle_app_server_event(&server, cloud_stream_loss(id, will_retry))
                .await;
        } else {
            server_events
                .send(cloud_stream_loss(id, will_retry))
                .unwrap();
        }
        app.handle_startup_thread_started(
            &mut server,
            Ok(AppServerStartedThread {
                session: test_thread_session(id, app.config.cwd.to_path_buf()),
                turns: Vec::new(),
                blocks_direct_input: false,
                task_tools_available: false,
            }),
        )
        .await?;
        let mut submitted = || {
            std::iter::from_fn(|| events.try_recv().ok())
                .chain(std::iter::from_fn(|| ops.try_recv().ok()).map(AppEvent::CodexOp))
                .filter_map(|event| match event {
                    AppEvent::SubmitThreadOp {
                        op: Op::UserTurn { items, .. },
                        ..
                    }
                    | AppEvent::CodexOp(Op::UserTurn { items, .. }) => Some(items),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        assert!(app.chat_widget.thread_stream_disconnected);
        assert_eq!(
            app.chat_widget.queued_user_message_texts(),
            ["initial", "follow-up"]
        );
        assert!(submitted().is_empty());
        if will_retry {
            let command = commands.recv().await.unwrap();
            let CloudOperation::ResumeDisconnectedThread {
                thread_id,
                require_history: false,
                release,
                ..
            } = command.operation
            else {
                panic!("expected recovery of the startup thread")
            };
            assert_eq!(thread_id, id.to_string());
            let mut thread = overview_thread(id, /*parent_thread_id*/ None, "Startup", Idle);
            let answer =
                |text| serde_json::json!({"type":"agentMessage","id":"answer","text":text});
            let newer = matches!(
                case,
                NewerTurn | NewerTurnBeforeFirstItem | ReturnAfterNewerTurn
            );
            let pending = if matches!(
                case,
                MissingReply | NewerTurnBeforeFirstItem | ReturnAfterNewerTurn
            ) {
                vec![]
            } else {
                vec![serde_json::from_value(answer("The guide"))?]
            };
            if stale {
                let turn = test_turn("stale", TurnStatus::InProgress, pending.clone());
                thread.turns.push(turn);
            }
            thread.cwd = app.config.cwd.clone().into();
            let settings = serde_json::json!({"thread":thread,"model":"gpt-5.5","modelProvider":thread.model_provider,"cwd":thread.cwd,"approvalPolicy":"never","approvalsReviewer":"user","sandbox":{"type":"readOnly"}});
            command.response.send(Ok(Ok(settings.clone()))).unwrap();
            let read = commands.recv().await.unwrap();
            assert!(matches!(read.operation, CloudOperation::Request(request)
                if matches!(request.as_ref(), ClientRequest::ThreadRead { params, .. }
                    if params.include_turns && params.thread_id == thread.id)));
            let response = serde_json::json!({"thread": thread});
            read.response.send(Ok(Ok(response))).unwrap();
            let mut tui = crate::tui::test_support::make_test_tui()?;
            assert!(finish_cloud_phase(&mut app, &mut tui, &mut server).await?);
            let (ack, restored_turn_id) = release.await.unwrap();
            assert_eq!(restored_turn_id.as_deref(), stale.then_some("stale"));
            ack.send(Ok(())).unwrap();
            let mut attempt = app.reconnect.cloud_resume.take().unwrap();
            let outcome = (&mut attempt.task).await?;
            app.finish_cloud_resume(&mut tui, &mut server, attempt, outcome)
                .await?;
            let marker = AppServerEvent::ThreadStreamReconnected(id.to_string());
            if stale {
                assert!(submitted().is_empty());
                assert!(app.chat_widget.is_task_running_for_test());
                let status = codex_app_server_protocol::ThreadStatusChangedNotification {
                    thread_id: id.to_string(),
                    status: Idle,
                };
                let event = Box::new(ServerNotification::ThreadStatusChanged(status));
                let idle = || AppServerEvent::CloudInventoryChanged(Some(event.clone()));
                if newer {
                    // B starts in the held prefix before A's terminal header is visible.
                    app.enqueue_thread_notification(id, turn_started_notification(id, "newer"))
                        .await?;
                }
                app.handle_app_server_event(&server, idle()).await;
                app.handle_app_server_event(&server, marker).await;
                if matches!(case, ReturnAfterNewerTurn) {
                    // Leave after B starts. The retained stream still owes A's final.
                    let owner = server.backend_id();
                    app.bind_test_backend(owner);
                    app.backend_registry.connect(&server);
                    let input = app.chat_widget.capture_thread_input_state();
                    app.retain_thread_subscriptions();
                    for destination in [ThreadId::new(), id] {
                        let started = AppServerStartedThread {
                            session: test_thread_session(destination, app.config.cwd.to_path_buf()),
                            turns: Vec::new(),
                            blocks_direct_input: false,
                            task_tools_available: false,
                        };
                        app.replace_chat_widget_with_app_server_thread(
                            &mut tui,
                            started,
                            crate::app::session_lifecycle::ThreadAttachPresentation::SessionLineage,
                            /*initial_user_message*/ None,
                        )
                        .await?;
                        if destination != id {
                            assert!(app.chat_widget.pending_cloud_status.is_none());
                        }
                    }
                    app.chat_widget.restore_thread_input_state(
                        input,
                        crate::chatwidget::ThreadInputStateRestoreMode {
                            preserve_in_flight_turn: true,
                        },
                    );
                }
                tokio::time::pause();
                let probe = commands.recv().await.unwrap();
                let page = |status| serde_json::json!({"data": [test_turn("stale", status, vec![])], "nextCursor": null, "backwardsCursor": null});
                assert!(
                    matches!(probe.operation, CloudOperation::ProbeRestoredTurn {thread_id,..} if thread_id==thread.id)
                );
                probe
                    .response
                    .send(Ok(Ok(page(TurnStatus::InProgress))))
                    .unwrap();
                let outage = commands.recv().await.unwrap();
                outage
                    .response
                    .send(Err(std::io::ErrorKind::ConnectionAborted.into()))
                    .unwrap();
                let mut retry = commands.recv().await.unwrap();
                if matches!(case, NewerTurnBeforeFirstItem | ReturnAfterNewerTurn) {
                    retry
                        .response
                        .send(Ok(Ok(serde_json::json!({
                            "data":[test_turn("newer", TurnStatus::InProgress, vec![])],
                            "nextCursor":"older", "backwardsCursor":null
                        }))))
                        .unwrap();
                    retry = commands.recv().await.unwrap();
                    assert!(
                        matches!(&retry.operation, CloudOperation::ProbeRestoredTurn {cursor:Some(cursor),..} if cursor=="older")
                    );
                }
                tokio::time::resume();
                assert_eq!(
                    app.active_turn_id_for_thread(id).await.as_deref(),
                    Some(if newer { "newer" } else { "stale" })
                );
                assert!(app.chat_widget.is_task_running_for_test());
                assert!(submitted().is_empty());
                app.enqueue_thread_notification(id, turn_started_notification(id, "stale"))
                    .await?;
                app.handle_app_server_event(&server, idle()).await;
                assert!(submitted().is_empty());
                if newer {
                    app.enqueue_thread_notification(
                        id,
                        turn_completed_notification(id, "newer", TurnStatus::Completed),
                    )
                    .await?;
                    app.handle_app_server_event(&server, idle()).await;
                    app.drain_outgoing_thread_events(/*reattached*/ None).await;
                    assert!(!app.chat_widget.is_user_turn_pending_or_running());
                    assert!(submitted().is_empty());
                }
                // A still needs reconciliation, even if B has finished.
                app.chat_widget.apply_external_edit("later".into());
                app.chat_widget.handle_key_event(KeyCode::Enter.into());
                assert_eq!(
                    app.chat_widget.queued_user_message_texts(),
                    ["initial", "follow-up", "later"]
                );
                let CloudOperation::ProbeRestoredTurn { refresh, .. } = retry.operation else {
                    panic!("expected retry");
                };
                let outcome = if matches!(case, ProbeDenied) {
                    app.chat_widget.apply_external_edit("unsent draft".into());
                    Err(std::io::Error::other(
                        "Your account no longer has access to this cloud conversation.",
                    ))
                } else {
                    if matches!(case, LateDelta) {
                        app.enqueue_thread_notification(
                            id,
                            agent_message_delta_notification(id, "stale", "answer", " is ready"),
                        )
                        .await?;
                    }
                    let headers = if matches!(case, NewerTurn) {
                        serde_json::json!({"data": [
                            test_turn("newer", TurnStatus::InProgress, vec![]),
                            test_turn("stale", TurnStatus::Completed, vec![])
                        ], "nextCursor":null, "backwardsCursor":null})
                    } else {
                        page(TurnStatus::Completed)
                    };
                    Ok(Ok(headers))
                };
                retry.response.send(outcome).unwrap();
                let Some(crate::chatwidget::PendingCloudStatus::CheckingIdle(_, task)) =
                    app.chat_widget.pending_cloud_status.as_mut()
                else {
                    panic!("expected confirmation of the restored turn")
                };
                let result = task.await?;
                if matches!(case, HeaderOnly) {
                    if editing {
                        // The final item arrived live before the worker intercepted the header.
                        let item = serde_json::from_value(answer("The guide is ready."))?;
                        app.enqueue_thread_notification(id, completed_item(id, "stale", item))
                            .await?;
                    }
                    // The worker caught the restored turn's terminal header on its
                    // replacement attachment before this probe result was consumed.
                    let mut loss = cloud_stream_loss(id, /*will_retry*/ true);
                    let AppServerEvent::ThreadStreamDisconnected(error) = &mut loss else {
                        unreachable!()
                    };
                    error.turn_id = "stale".into();
                    server_events.send(loss).unwrap();
                }
                app.finish_cloud_idle_check(&mut server, Some(result)).await;
                if matches!(case, ProbeDenied) {
                    assert!(refresh.await.is_err());
                    assert!(app.chat_widget.thread_stream_disconnected);
                    let input = app.chat_widget.capture_thread_input_state().unwrap();
                    assert!(input.reconnect_pending);
                    assert_eq!(
                        app.chat_widget.queued_user_message_texts(),
                        ["initial", "follow-up", "later"]
                    );
                    assert_eq!(app.chat_widget.composer_text_with_pending(), "unsent draft");
                    let error = std::iter::from_fn(|| events.try_recv().ok())
                        .filter_map(|event| match event {
                            AppEvent::InsertHistoryCell(cell) => {
                                Some(lines_to_single_string(&cell.display_lines(/*width*/ 120)))
                            }
                            _ => None,
                        })
                        .last()
                        .unwrap();
                    insta::assert_snapshot!(error, @"■ Your account no longer has access to this cloud conversation.");
                    continue;
                }
                assert!(submitted().is_empty());
                if matches!(case, HeaderOnly) {
                    assert!(refresh.await.is_err());
                } else {
                    refresh.await?;
                    app.handle_app_server_event(
                        &server,
                        cloud_stream_loss(id, /*will_retry*/ true),
                    )
                    .await;
                }
                let command = commands.recv().await.unwrap();
                let CloudOperation::ResumeDisconnectedThread { release, .. } = command.operation
                else {
                    panic!("expected recovery of the saved reply")
                };
                command.response.send(Ok(Ok(settings))).unwrap();
                // The item projection still trails the confirmed header for two reads.
                tokio::time::pause();
                let reply = serde_json::from_value(answer("The guide is ready."))?;
                for (i, items) in [pending.clone(), pending, vec![reply]]
                    .into_iter()
                    .enumerate()
                {
                    let status = if matches!(case, HeaderOnly) && i == 0 {
                        TurnStatus::InProgress
                    } else {
                        TurnStatus::Completed
                    };
                    let mut turn = test_turn("stale", status, items);
                    if matches!(case, MissingReply) && i > 0 {
                        // A completed but unphased progress message can precede the final.
                        let progress = serde_json::from_value(serde_json::json!({
                            "type":"agentMessage","id":"progress","text":"Checking","completedAtMs":1
                        }))?;
                        turn.items.insert(0, progress);
                    }
                    thread.turns = vec![turn];
                    if newer {
                        thread
                            .turns
                            .push(test_turn("newer", TurnStatus::Completed, vec![]));
                    }
                    let read = commands.recv().await.unwrap();
                    read.response
                        .send(Ok(Ok(serde_json::json!({"thread":thread}))))
                        .unwrap();
                }
                tokio::time::resume();
                assert!(finish_cloud_phase(&mut app, &mut tui, &mut server).await?);
                assert!(submitted().is_empty());
                let (ack, _) = release.await.unwrap();
                ack.send(Ok(())).unwrap();
                app.chat_widget.set_queue_autosend_suppressed(editing);
                let phase = finish_cloud_phase(&mut app, &mut tui, &mut server);
                assert!(!drive_automatic_recovery(phase, &mut commands).await?);
                assert_eq!(app.active_turn_id_for_thread(id).await, None);
                if matches!(case, HeaderOnly | LostReply) {
                    let response = app.chat_widget.pending_notification.take().map(|alert| {
                        let crate::chatwidget::Notification::AgentTurnComplete { response } = alert
                        else {
                            panic!("expected a turn completion alert");
                        };
                        response
                    });
                    assert_eq!(
                        response.as_deref(),
                        (editing && matches!(case, HeaderOnly)).then_some("The guide is ready.")
                    );
                    if editing {
                        assert!(submitted().is_empty());
                        app.enqueue_thread_notification(
                            id,
                            turn_completed_notification(id, "stale", TurnStatus::Completed),
                        )
                        .await?;
                        app.drain_outgoing_thread_events(/*reattached*/ None).await;
                        assert!(app.chat_widget.pending_notification.is_none());
                        app.chat_widget
                            .set_queue_autosend_suppressed(/*suppressed*/ false);
                        assert!(app.chat_widget.maybe_send_next_queued_input());
                    }
                }
                assert_eq!(submitted(), [text_input("initial")]);
                insta::allow_duplicates! {
                    insta::assert_snapshot!(app.chat_widget.last_agent_markdown_text().unwrap_or_default(), @"The guide is ready.");
                }
                // A delayed duplicate cannot resurrect the confirmed terminal turn.
                app.enqueue_thread_notification(id, turn_started_notification(id, "stale"))
                    .await?;
                app.drain_outgoing_thread_events(/*reattached*/ None).await;
                assert_eq!(app.active_turn_id_for_thread(id).await, None);
                app.enqueue_thread_notification(id, turn_started_notification(id, "live"))
                    .await?;
                app.handle_app_server_event(&server, idle()).await;
                assert!(app.chat_widget.is_task_running_for_test());
                assert_eq!(
                    app.active_turn_id_for_thread(id).await.as_deref(),
                    Some("live")
                );
                assert!(submitted().is_empty());
            } else {
                app.handle_app_server_event(&server, marker).await;
                assert_eq!(submitted(), [text_input("initial")]);
            }
            let expected = if stale {
                vec!["follow-up", "later"]
            } else {
                vec!["follow-up"]
            };
            assert_eq!(app.chat_widget.queued_user_message_texts(), expected);
            if stale {
                app.chat_widget.handle_key_event(KeyCode::Up.into());
                assert_eq!(app.chat_widget.composer_text_with_pending(), "later");
            }
            // Local recall belongs to the original composer. The navigation case
            // checks its restored queue and the prompt entered after returning.
            if !matches!(case, ReturnAfterNewerTurn) {
                app.chat_widget.handle_key_event(KeyCode::Up.into());
                assert_eq!(app.chat_widget.composer_text_with_pending(), "initial");
            }
        } else {
            app.drain_outgoing_thread_events(/*reattached*/ None).await;
            assert!(!app.chat_widget.is_task_running_for_test());
            assert_eq!(
                app.threads.thread_event_channels[&id].attachment(),
                crate::app::thread_events::ThreadEventAttachment::ReplayOnly
            );
            assert!(commands.try_recv().is_err());
            assert!(submitted().is_empty());
        }
        let parked = ThreadId::new();
        let owner = if will_retry {
            server.backend_id()
        } else {
            crate::backend_id::BackendId::new()
        };
        app.ensure_thread_channel(parked).backend_id = Some(owner);
        app.handle_app_server_event(&server, cloud_stream_loss(parked, /*will_retry*/ true))
            .await;
        let store = app.threads.thread_event_channels[&parked]
            .store
            .lock()
            .await;
        if will_retry {
            assert!(
                matches!(store.buffer.back(), Some(ThreadBufferedEvent::Notification(n)) if matches!(n.as_ref(), ServerNotification::Error(e) if !e.will_retry && e.error.message == "Cloud stream ended. Reopen the conversation to reconnect."))
            );
        } else {
            assert!(store.buffer.is_empty());
        }
        assert_eq!(app.chat_widget.thread_stream_disconnected, !will_retry);
    }
    Ok(())
}

#[tokio::test]
async fn reopening_disconnected_cloud_thread_resumes_only_unsent_input() -> Result<()> {
    use crate::app_command::CloudSubmissionIntent;
    use crate::app_server_session::user_message_submission::UserMessageAdmission;

    use BeforeLoss::*;
    enum BeforeLoss {
        PendingSteer,
        LocalStop,
        PlainTab,
        CheckingIdle,
    }
    for (before_loss, status, will_retry, restored) in [
        (PendingSteer, TurnStatus::Completed, false, "running"),
        (PendingSteer, TurnStatus::InProgress, false, "running"),
        (PendingSteer, TurnStatus::InProgress, true, "running"),
        (PendingSteer, TurnStatus::InProgress, true, "newer"),
        (LocalStop, TurnStatus::Interrupted, false, "running"),
        (PlainTab, TurnStatus::Interrupted, false, "running"),
        (CheckingIdle, TurnStatus::Completed, true, "running"),
    ] {
        let (mut app, mut events, mut ops) = make_test_app_with_channels().await;
        let mut tui = crate::tui::test_support::make_test_tui()?;
        let [original, other] = std::array::from_fn(|_| ThreadId::new());
        let (client, mut commands, _stream) =
            codex_app_server_client::CloudClient::channel(/*capacity*/ 1);
        let backend_id = crate::backend_id::BackendId::new();
        let mut server = AppServerSession::new(
            backend_id,
            codex_app_server_client::AppServerClient::Cloud(client),
            crate::ThreadParamsMode::Cloud,
        );
        app.app_server_target = AppServerTarget::Cloud;
        let session = test_thread_session(original, app.config.cwd.to_path_buf());
        app.enqueue_primary_thread_session(session, Vec::new())
            .await?;
        app.bind_test_backend(backend_id);
        app.chat_widget.thread_params_mode = crate::ThreadParamsMode::Cloud;
        let started = turn_started_notification(original, "running");
        app.chat_widget
            .handle_server_notification(started, /*replay_kind*/ None);
        let mut echoed = test_user_message("receipt", "steer");
        if matches!(before_loss, PendingSteer | LocalStop) {
            app.chat_widget.apply_external_edit("steer".into());
            app.chat_widget.handle_key_event(KeyCode::Enter.into());
            let op = next_user_turn_op(&mut ops);
            let input = app.chat_widget.capture_thread_input_state().unwrap();
            let id = &input.pending_steers[0].client_id;
            let admission = UserMessageAdmission::Steered("running".into());
            app.chat_widget.user_message_admitted(admission, &op, id);
            if let ThreadItemPayload::UserMessage { client_id, .. } = &mut echoed {
                *client_id = Some(id.clone());
            }
        }
        let receipt = completed_item(original, "running", echoed);
        if matches!(before_loss, CheckingIdle) {
            app.start_cloud_idle_check(
                backend_id,
                server.request_handle(),
                original,
                "running".into(),
            );
        }
        app.chat_widget.apply_external_edit("follow-up".into());
        app.chat_widget.handle_key_event(KeyCode::Tab.into());
        app.chat_widget.apply_external_edit("draft".into());
        if matches!(before_loss, LocalStop) {
            // With the steer confirmed, Esc requests an ordinary stop.
            app.chat_widget
                .handle_server_notification(receipt.clone(), /*replay_kind*/ None);
            app.chat_widget.record_cloud_interrupt("running");
        }
        app.handle_app_server_event(&server, cloud_stream_loss(original, will_retry))
            .await;
        if will_retry {
            let command = commands.recv().await.unwrap();
            assert!(matches!(
                command.operation,
                codex_app_server_client::CloudOperation::ResumeDisconnectedThread { .. }
            ));
            let error = std::io::Error::other("History unavailable");
            command.response.send(Err(error)).unwrap();
            assert!(!finish_cloud_phase(&mut app, &mut tui, &mut server).await?);
        }
        assert!(app.chat_widget.thread_stream_disconnected);
        assert!(!app.chat_widget.maybe_send_next_queued_input());
        let expected = [(CloudSubmissionIntent::StartIfIdle, text_input("follow-up"))];
        let mut submissions = || {
            std::iter::from_fn(|| events.try_recv().ok())
                .filter_map(|event| match event {
                    AppEvent::SubmitThreadOp { op, .. } | AppEvent::CodexOp(op) => Some(op),
                    _ => None,
                })
                .chain(std::iter::from_fn(|| ops.try_recv().ok()))
                .filter_map(|op| match op {
                    Op::UserTurn {
                        cloud_submission,
                        items,
                        ..
                    } => Some((cloud_submission, items)),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        assert!(submissions().is_empty());
        let running = status == TurnStatus::InProgress;
        let interrupted = status == TurnStatus::Interrupted;
        let saved_reply = matches!(before_loss, CheckingIdle);
        let items = if saved_reply {
            vec![test_agent_message("reply", "Finished.")]
        } else {
            vec![]
        };
        for (id, turns) in [
            (other, vec![]),
            (original, vec![test_turn(restored, status, items)]),
        ] {
            let prepared = super::super::resume_preparation::PreparedResume {
                backend_id,
                config: app.config.clone(),
                local_settings: app.local_settings.clone(),
                thread: AppServerStartedThread {
                    session: test_thread_session(id, app.config.cwd.to_path_buf()),
                    turns,
                    blocks_direct_input: false,
                    task_tools_available: true,
                },
                restored_blank_session: false,
                view: ThreadOpenState::default(),
            };
            drive_automatic_recovery(
                app.activate_prepared_session(&mut tui, &mut server, prepared),
                &mut commands,
            )
            .await?;
            assert_eq!(app.chat_widget.thread_id(), Some(id));
            if id == other {
                assert!(submissions().is_empty());
            }
        }
        let chat = &mut app.chat_widget;
        if saved_reply {
            assert_eq!(submissions(), expected);
            assert_eq!(chat.composer_text_with_pending(), "draft");
            continue;
        }
        assert_eq!(submissions(), vec![]);
        if interrupted {
            assert_eq!(chat.queued_user_message_texts(), ["follow-up"]);
            assert_eq!(chat.composer_text_with_pending(), "draft");
            continue;
        }
        if running {
            let checking = matches!(
                &chat.pending_cloud_status,
                Some(crate::chatwidget::PendingCloudStatus::CheckingIdle(id, _)) if id == restored
            );
            assert_eq!(checking, will_retry);
            if will_retry {
                let legacy =
                    completed_item(original, "running", test_user_message("legacy", "steer"));
                chat.handle_server_notification(legacy, /*replay_kind*/ None);
                assert!(!chat.needs_cloud_receipt_scan());
            } else {
                chat.handle_server_notification(receipt.clone(), /*replay_kind*/ None);
            }
            assert!(submissions().is_empty());
            chat.handle_key_event(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT));
            assert_eq!(chat.composer_text_with_pending(), "draft");
            if !will_retry {
                chat.record_cloud_interrupt(restored);
                chat.handle_key_event(KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT));
                assert_eq!(chat.composer_text_with_pending(), "draft");
            }
            let completed = turn_completed_notification(original, restored, TurnStatus::Completed);
            chat.handle_server_notification(completed, /*replay_kind*/ None);
            if !will_retry {
                assert_eq!(submissions(), expected);
                continue;
            }
            assert!(submissions().is_empty());
        }
        // Even after turn completion, keep both inputs until the exact echo.
        let frame = render_bottom_popup(chat, /*width*/ 80);
        let visible = frame
            .lines()
            .map(str::trim)
            .filter(|line| {
                line.contains("follow-up") || line.ends_with("steer") || line.ends_with("draft")
            })
            .collect::<Vec<_>>();
        insta::allow_duplicates! {
            insta::assert_snapshot!(visible.join("\n"), @"
            • Queued follow-up inputs
            ↳ steer
            ↳ follow-up
            › draft
            ");
        }
        chat.handle_server_notification(receipt, /*replay_kind*/ None);
        assert_eq!(submissions(), expected);
        assert_eq!(chat.composer_text_with_pending(), "draft");
    }
    Ok(())
}

#[tokio::test]
async fn cloud_resume_picker_reconciles_admitted_steers() -> Result<()> {
    cloud_resume_picker_case(/*prefix*/ None).await?;
    cloud_resume_picker_case(Some("Live")).await
}

async fn cloud_resume_picker_case(prefix: Option<&'static str>) -> Result<()> {
    use crate::app::agents_overview::tests::overview_thread;
    use crate::app_server_session::user_message_submission::CloudModelSelection;
    use crate::app_server_session::user_message_submission::UserMessageAdmission;
    use codex_app_server_client::CloudOperation;
    use codex_app_server_protocol::AsyncUserInputQuestion;
    use codex_app_server_protocol::ItemCompletedNotification;
    use codex_app_server_protocol::ThreadItemEntry;
    use codex_app_server_protocol::TurnItemsView;
    use codex_context_fragments::AnsweredQuestion;
    use codex_context_fragments::ContextualUserFragment;
    use codex_protocol::models::MessagePhase;
    use codex_protocol_test_support::ContentItemTestExt;

    const FINISHED: &str = "The response finished while disconnected";
    macro_rules! assert_snapshot {
        ($value:expr, @$expected:literal) => {
            insta::allow_duplicates! { insta::assert_snapshot!($value, @$expected); }
        };
    }

    let (mut app, mut events, mut ops) = make_test_app_with_channels().await;
    app.local_settings.tui.show_tooltips = false;
    let [original, other, failed] = std::array::from_fn(|_| ThreadId::new());
    app.app_server_target = AppServerTarget::Cloud;
    app.enqueue_primary_thread_session(
        test_thread_session(original, app.config.cwd.to_path_buf()),
        Vec::new(),
    )
    .await?;

    let turn_id = "finished-turn";
    let mut client_ids = Vec::new();
    for _ in 0..2 {
        app.chat_widget.apply_external_edit("same text".into());
        app.chat_widget
            .handle_key_event(KeyEvent::from(KeyCode::Enter));
        let op = next_user_turn_op(&mut ops);
        let Op::UserTurn {
            client_user_message_id,
            ..
        } = &op
        else {
            unreachable!();
        };
        app.chat_widget.user_message_admitted(
            UserMessageAdmission::Steered(turn_id.into()),
            &op,
            client_user_message_id,
        );
        client_ids.push(client_user_message_id.clone());
    }
    let [confirmed_id, unmatched_id]: [String; 2] = client_ids.try_into().unwrap();
    let user_item = |client_id: String| ThreadItemPayload::UserMessage {
        id: format!("item-{client_id}"),
        client_id: Some(client_id),
        content: vec![UserInput::Text {
            text: "same text".into(),
            text_elements: Vec::new(),
        }],
    };
    const QUESTION_TITLES: [&str; 2] = ["Region?", "Size?"];
    let answer = |index: usize, answer: &str| {
        let id = serde_json::json!(["request_user_input_async", "missed-item", index]).to_string();
        AnsweredQuestion::new(&id, QUESTION_TITLES[index], answer)
            .render()
            .expect_text()
    };
    let agent_item = |id: &str, text: &str, phase| ThreadItemPayload::AgentMessage {
        file_environment: None,
        moderation: None,
        id: id.into(),
        text: text.into(),
        phase,
        memory_citation: None,
        delivery: None,
        questions: matches!(id, "missed-item" | "first").then(|| {
            QUESTION_TITLES
                .map(|title| AsyncUserInputQuestion {
                    title: title.into(),
                    options: None,
                })
                .to_vec()
        }),
        intelligent_ui: None,
    };
    let stored = agent_item("stored-item", "Canonical response", None);
    let commentary = agent_item(
        "commentary",
        "Commentary response",
        Some(MessagePhase::Commentary),
    );
    let ongoing = "ongoing-turn";
    let mut ongoing_turn = test_turn(
        ongoing,
        TurnStatus::InProgress,
        vec![
            commentary.clone(),
            agent_item("blank-item", "", None),
            agent_item("live-item", "Partial response", None),
            agent_item("late-directive", "::git-pu", None),
            agent_item("directive-item", "::git-st", None),
        ],
    );
    ongoing_turn.items[0].completed_at_ms = Some(1);
    ongoing_turn.items[1].started_at_ms = Some(1);
    ongoing_turn.items[3].started_at_ms = Some(1);
    ongoing_turn.items[4].started_at_ms = Some(1);
    let mut original_thread = overview_thread(
        original,
        /*parent_thread_id*/ None,
        "Original",
        ThreadStatus::Idle,
    );
    original_thread.cwd = app.config.cwd.clone().into();
    original_thread.turns = vec![test_turn(
        turn_id,
        TurnStatus::Completed,
        vec![user_item(confirmed_id.clone()), stored.clone()],
    )];
    let mut other_thread = overview_thread(
        other,
        /*parent_thread_id*/ None,
        "Other",
        ThreadStatus::Active {
            active_flags: Vec::new(),
        },
    );
    other_thread.cwd = app.config.cwd.clone().into();
    other_thread.turns = vec![ongoing_turn];

    let (client, mut commands, _server_events) =
        codex_app_server_client::CloudClient::channel(/*capacity*/ 1);
    let mut server = AppServerSession::new(
        crate::backend_id::BackendId::new(),
        codex_app_server_client::AppServerClient::Cloud(client),
        crate::ThreadParamsMode::Cloud,
    );
    let backend_id = server.backend_id();
    app.bind_test_backend(backend_id);
    let (resume_started, resume_pending) = oneshot::channel();
    let (release_resume, resume_release) = oneshot::channel();
    let mut failed_row = other_thread.clone();
    failed_row.id = failed.to_string();
    failed_row.session_id = failed_row.id.clone();
    failed_row.history_mode = ThreadHistoryMode::Paginated;
    let (sent_follow_up, mut follow_ups) = tokio::sync::mpsc::unbounded_channel();
    let unavailable = failed_row.clone();
    let serve = tokio::spawn(async move {
        let mut delayed_resume = Some((resume_started, resume_release));
        let mut stall_first_attach = true;
        let mut history_turns = Vec::new();
        let mut stale_pages = 0;
        let mut truncate_next_reply = true;
        let mut history_items = Vec::<ThreadItemEntry>::new();
        let mut resumed_threads = Vec::new();
        let mut submitted_unconfirmed_prompt = false;
        while let Some(mut command) = commands.recv().await {
            let (operation, scoped_history) = match command.operation {
                CloudOperation::PrepareThreadResume {
                    request_id,
                    params,
                    history,
                } => (
                    CloudOperation::Request(Box::new(ClientRequest::ThreadResume {
                        request_id,
                        params: *params,
                    })),
                    Some(history),
                ),
                operation => (operation, None),
            };
            let mut history_fails = false;
            let reply = match operation {
                CloudOperation::Request(request) => match *request {
                    ClientRequest::ThreadRead { params, .. } => {
                        let mut thread = if params.thread_id == original.to_string() {
                            original_thread.clone()
                        } else {
                            other_thread.clone()
                        };
                        if !params.include_turns {
                            thread.turns.clear();
                        }
                        Ok(serde_json::json!({"thread": thread}))
                    }
                    ClientRequest::ThreadResume { params, .. } => {
                        history_fails = params.thread_id == failed.to_string();
                        let mut thread = if history_fails {
                            unavailable.clone()
                        } else if params.thread_id == original.to_string() {
                            original_thread.clone()
                        } else {
                            other_thread.clone()
                        };
                        if params.thread_id == original.to_string()
                            && resumed_threads.contains(&params.thread_id)
                        {
                            thread.turns.push(test_turn(
                                "missed-turn",
                                TurnStatus::Completed,
                                vec![agent_item("missed-item", "Missed response", None)],
                            ));
                        }
                        if !history_fails {
                            resumed_threads.push(params.thread_id);
                        }
                        Ok(serde_json::json!({
                            "thread": thread,
                            "model": "gpt-5.5",
                            "modelProvider": thread.model_provider,
                            "cwd": thread.cwd,
                            "approvalPolicy": "never",
                            "approvalsReviewer": "user",
                            "sandbox": {"type": "readOnly"},
                        }))
                    }
                    ClientRequest::ThreadTurnsList { params, .. } => {
                        assert_eq!(params.cursor, None);
                        let data = match stale_pages {
                            2 => vec![test_turn("earlier", TurnStatus::Completed, vec![])],
                            _ => history_turns.clone(),
                        };
                        Ok(serde_json::json!({ "data": data }))
                    }
                    ClientRequest::ThreadItemsList { .. } if stale_pages > 0 => {
                        stale_pages -= 1;
                        // The newest known reply survives, but the exhausted page lost an older reply.
                        let page: Vec<_> = history_items
                            .iter()
                            .filter(|row| matches!(row.item.id(), "missed-item" | "active-item"))
                            .collect();
                        Ok(serde_json::json!({"data": page}))
                    }
                    ClientRequest::ThreadItemsList { params, .. } => {
                        let mut page = history_items.clone();
                        let mut next_cursor = None;
                        if prefix.is_some() && resumed_threads.len() >= 4 {
                            let count = if resumed_threads.len() == 4 { 2 } else { 1 };
                            let older = page.split_off(count);
                            if params.cursor.is_none() {
                                next_cursor = Some("older");
                            } else {
                                assert_eq!(
                                    params.cursor,
                                    Some(ThreadItemsListCursor::Opaque("older".into()))
                                );
                                page = older;
                            }
                        } else {
                            assert_eq!(params.cursor, None);
                        }
                        if let Some(later) =
                            page.iter_mut().find(|row| row.item.id() == "later-item")
                            && std::mem::take(&mut truncate_next_reply)
                        {
                            let text = if prefix.is_some() {
                                later.item.started_at_ms = Some(1);
                                "New response"
                            } else {
                                "New"
                            };
                            later.item.payload = agent_item("later-item", text, None);
                        }
                        Ok(serde_json::json!({"data": page,"nextCursor": next_cursor}))
                    }
                    ClientRequest::ThreadUnsubscribe { .. } => {
                        Ok(serde_json::json!({"status": "unsubscribed"}))
                    }
                    ClientRequest::ThreadLoadedList { .. } => {
                        Ok(serde_json::json!({"data": [], "nextCursor": null}))
                    }
                    ClientRequest::ThreadGoalGet { .. } => Ok(serde_json::json!({"goal": null})),
                    ClientRequest::TurnStart { params, .. }
                        if params.input == text_input(FOLLOW_UP) =>
                    {
                        sent_follow_up.send(()).unwrap();
                        Ok(
                            serde_json::json!({"turn": test_turn("last", TurnStatus::InProgress, Vec::new())}),
                        )
                    }
                    ClientRequest::TurnStart { .. } | ClientRequest::TurnSteer { .. } => {
                        panic!("resuming must not send a turn")
                    }
                    _ => Err(JSONRPCErrorError {
                        code: -32601,
                        message: "unsupported by the resume test".into(),
                        data: None,
                    }),
                },
                CloudOperation::SubmitUserMessage(params) if !submitted_unconfirmed_prompt => {
                    assert_eq!(params.thread_id, original.to_string());
                    assert_eq!(params.input, text_input("Unconfirmed prompt"));
                    submitted_unconfirmed_prompt = true;
                    continue;
                }
                CloudOperation::SubmitUserMessage(_) => panic!("resuming must not send a message"),
                CloudOperation::ResumeDisconnectedThread { .. } if resumed_threads.len() == 5 => {
                    Err(JSONRPCErrorError {
                        code: -32000,
                        message: "Cloud access expired".into(),
                        data: None,
                    })
                }
                CloudOperation::ResumeDisconnectedThread {
                    thread_id, release, ..
                } => {
                    if std::mem::take(&mut stall_first_attach) {
                        command.response.closed().await;
                        continue;
                    }
                    assert_eq!(thread_id, original.to_string());
                    tokio::spawn(async move {
                        if let Ok((ack, _)) = release.await {
                            let _ = ack.send(Ok(()));
                        }
                    });
                    resumed_threads.push(thread_id);
                    // On first recovery, omit the active turn and then its reply.
                    stale_pages = if delayed_resume.is_some() { 2 } else { 0 };
                    let mut thread = original_thread.clone();
                    history_turns = std::mem::take(&mut thread.turns);
                    let remote_answer = match prefix {
                        None => answer(0, "remote"),
                        Some(_) => {
                            AnsweredQuestion::new("missed-item", QUESTION_TITLES[0], "remote")
                                .render()
                                .expect_text()
                        }
                    };
                    let mut missed = test_turn(
                        "missed-turn",
                        TurnStatus::Completed,
                        vec![
                            agent_item("missed-item", "Missed", None),
                            ThreadItemPayload::UserMessage {
                                id: "remote-answer".into(),
                                client_id: Some("other-client".into()),
                                content: text_input(&remote_answer),
                            },
                        ],
                    );
                    // The item page still has a partial reply after the stream completed it.
                    missed.items[0].started_at_ms = Some(1);
                    history_turns.push(missed);
                    let mut ongoing = test_turn(
                        "ongoing",
                        TurnStatus::InProgress,
                        vec![agent_item("first", "Earlier response", None)],
                    );
                    let text = if let Some((started, release)) = delayed_resume.take() {
                        ongoing.items[0].started_at_ms = Some(1);
                        started.send(()).unwrap();
                        release.await.unwrap();
                        prefix
                    } else if resumed_threads.len() == 4 {
                        ongoing.items[0].completed_at_ms = Some(1);
                        Some("Live response")
                    } else {
                        ongoing.status = TurnStatus::Completed;
                        ongoing.items[0].completed_at_ms = Some(1);
                        Some("Final live response")
                    };
                    if let Some(text) = text {
                        ongoing
                            .items
                            .push(codex_app_server_protocol::ThreadItem::untimed(agent_item(
                                "active-item",
                                text,
                                None,
                            )));
                    }
                    if resumed_threads.len() >= 4 && prefix.is_some() {
                        let mut long = codex_app_server_protocol::ThreadItem::untimed(agent_item(
                            "middle",
                            &"paragraph\n\n".repeat(500),
                            None,
                        ));
                        long.completed_at_ms = Some(1);
                        ongoing.items.insert(/*index*/ 1, long);
                    }
                    history_turns.push(ongoing);
                    if resumed_threads.len() == 5 {
                        history_turns.push(test_turn(
                            "later-turn",
                            TurnStatus::Completed,
                            vec![agent_item("later-item", FINISHED, None)],
                        ));
                    }
                    if resumed_threads.len() == 5 && prefix.is_some() {
                        // A newer reply fills the viewport after the streamed turn finishes offline.
                        history_turns.push(test_turn(
                            "newest",
                            TurnStatus::Completed,
                            vec![agent_item(
                                "newest-item",
                                &"paragraph\n\n".repeat(500),
                                None,
                            )],
                        ));
                    }
                    history_turns.reverse();
                    history_items.clear();
                    for turn in &mut history_turns {
                        turn.items_view = TurnItemsView::NotLoaded;
                        history_items.extend(turn.items.drain(..).rev().map(|item| {
                            ThreadItemEntry {
                                turn_id: turn.id.clone(),
                                output_deferred: false,
                                started_at_ms: item.started_at_ms,
                                completed_at_ms: item.completed_at_ms,
                                item,
                            }
                        }));
                    }
                    thread.history_mode = ThreadHistoryMode::Paginated;
                    Ok(serde_json::json!({
                        "thread": thread,
                        "model": "gpt-5.5",
                        "modelProvider": thread.model_provider,
                        "cwd": thread.cwd,
                        "approvalPolicy": "never",
                        "approvalsReviewer": "user",
                        "sandbox": {"type": "readOnly"},
                    }))
                }
                CloudOperation::Shutdown => {
                    command
                        .response
                        .send(Ok(Ok(serde_json::Value::Null)))
                        .unwrap();
                    break;
                }
                CloudOperation::UnsubscribeIfIdle { .. } => Ok(serde_json::Value::Null),
                _ => panic!("unexpected Cloud operation while resuming"),
            };
            command.response.send(Ok(reply)).unwrap();
            if let Some(mut scoped_history) = scoped_history {
                if history_fails {
                    let items = scoped_history.recv().await.unwrap();
                    assert!(matches!(items.operation, CloudOperation::Request(request)
                        if matches!(request.as_ref(), ClientRequest::ThreadItemsList { params, .. } if params.thread_id == failed.to_string())));
                    let turns = scoped_history.recv().await.unwrap();
                    assert!(matches!(turns.operation, CloudOperation::Request(request)
                        if matches!(request.as_ref(), ClientRequest::ThreadTurnsList { params, .. } if params.thread_id == failed.to_string())));
                    turns
                        .response
                        .send(Ok(Err(JSONRPCErrorError {
                            code: -32000,
                            message: "history unavailable".into(),
                            data: None,
                        })))
                        .unwrap();
                    assert!(
                        scoped_history.recv().await.is_none(),
                        "failed B must not commit"
                    );
                    assert!(items.response.is_closed());
                    continue;
                }
                let commit = scoped_history.recv().await.unwrap();
                assert!(matches!(
                    commit.operation,
                    CloudOperation::CommitPreparedResume
                ));
                commit
                    .response
                    .send(Ok(Ok(serde_json::Value::Null)))
                    .unwrap();
            }
        }
        resumed_threads
    });

    let completed = |thread_id: ThreadId, turn_id: &str, item| {
        ServerNotification::ItemCompleted(ItemCompletedNotification::new(
            thread_id.to_string(),
            turn_id.into(),
            item,
            /*started_at_ms*/ None,
            /*completed_at_ms*/ 1,
        ))
    };
    let rendered_responses = |app: &App| {
        app.transcript_cells
            .iter()
            .flat_map(|cell| cell.display_lines(/*width*/ 80))
            .map(|line| line.to_string())
            .filter(|line| line.starts_with("• ") && line.contains("response"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let rendered_transcript = |app: &App| {
        app.transcript_cells
            .iter()
            .flat_map(|cell| cell.display_lines(/*width*/ 80))
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n")
    };
    let mut tui = crate::tui::test_support::make_test_tui()?;
    while events.try_recv().is_ok() {}
    for thread_id in [other, original] {
        // The stub can resume without a verified saved login. Retire the previous lookup.
        app.refresh_cloud_account_skills(&server);
        assert!(app.backend_registry.skill_lookup(backend_id).is_some());
        app.apply_resume_picker_selection(
            &mut tui,
            &mut server,
            SessionSelection::Resume(SessionTarget {
                backend_id,
                path: None,
                thread_id,
                cwd: None,
                history_mode: None,
            }),
        )
        .await?;
        assert_eq!(app.backend_registry.skill_lookup(backend_id), None);
        drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
        assert_eq!(app.chat_widget.thread_id(), Some(thread_id));
        if thread_id == other {
            assert_snapshot!(rendered_responses(&app), @"
            • Commentary response
            • Partial response
            ");
            assert!(rendered_transcript(&app).contains("::git-st"));
            assert_eq!(app.chat_widget.last_agent_markdown_text(), Some("::git-st"));
            let directive = agent_item("directive-item", r#"::git-stage{cwd="/repo"}"#, None);
            for notification in [
                agent_message_delta_notification(other, ongoing, "directive-item", "age"),
                completed(other, ongoing, directive.clone()),
            ] {
                app.enqueue_thread_notification(other, notification).await?;
                let event = app.pop_active_thread_event().unwrap();
                app.handle_thread_event_now(event);
            }
            drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
            assert!(!rendered_transcript(&app).contains("::git-st"));
            assert!(app.transcript_cells.iter().all(|cell| {
                !cell
                    .copy_source()
                    .is_some_and(|source| source.contains("::git-st"))
            }));
            assert_eq!(app.chat_widget.last_agent_markdown_text(), Some("::git-pu"));
            let mut view = crate::transcript_view::TranscriptView::default();
            let area = ratatui::layout::Rect::new(0, 0, 80, 20);
            view.render(
                area,
                &mut ratatui::buffer::Buffer::empty(area),
                &app.transcript_cells,
            );
            assert!(view.begin_copy_mode(&app.transcript_cells, /*guard*/ None));
            let selection = view.selected_text(&app.transcript_cells).unwrap();
            let mut copied = String::new();
            view.copy_selected_text_with(
                &app.transcript_cells,
                &selection,
                /*clear_selection*/ false,
                |text, _| {
                    copied = text.to_owned();
                    Ok(crate::clipboard_copy::CopyStatus::Confirmed)
                },
            )
            .unwrap();
            assert_eq!(copied, "::git-pu");
            for notification in [
                agent_message_delta_notification(other, ongoing, "live-item", "Live response "),
                agent_message_delta_notification(other, ongoing, "late-directive", "sh"),
                completed(
                    other,
                    ongoing,
                    agent_item(
                        "late-directive",
                        r#"::git-push{cwd="/repo" branch="feat"}"#,
                        None,
                    ),
                ),
            ] {
                app.enqueue_thread_notification(other, notification).await?;
                let event = app.pop_active_thread_event().unwrap();
                app.handle_thread_event_now(event);
            }
            drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
            let intermediate = rendered_transcript(&app);
            assert!(intermediate.contains("Live response"));
            assert!(!intermediate.contains("::git-pu"));
            for notification in [
                agent_message_delta_notification(
                    other,
                    ongoing,
                    "commentary",
                    "Commentary response",
                ),
                completed(other, ongoing, commentary.clone()),
                agent_message_delta_notification(other, ongoing, "live-item", "continues"),
                completed(
                    other,
                    ongoing,
                    agent_item("live-item", "Canonical final response", None),
                ),
                completed(
                    other,
                    ongoing,
                    agent_item("live-item", "Canonical final response", None),
                ),
                completed(other, ongoing, directive),
                agent_message_delta_notification(other, ongoing, "blank-item", "Earlier "),
                completed(
                    other,
                    ongoing,
                    agent_item("blank-item", "Earlier final response", None),
                ),
                turn_completed_notification(other, ongoing, TurnStatus::Completed),
            ] {
                app.enqueue_thread_notification(other, notification).await?;
                let event = app.pop_active_thread_event().unwrap();
                app.handle_thread_event_now(event);
            }
            drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
            let live_responses = rendered_responses(&app);
            let live_transcript = rendered_transcript(&app);
            assert!(!live_transcript.contains("::git-st"));
            assert!(!live_transcript.contains("::git-pu"));
            assert_eq!(
                app.chat_widget.last_agent_markdown_text(),
                Some("Canonical final response")
            );
            assert_snapshot!(&live_responses, @"
            • Commentary response
            • Earlier final response
            • Canonical final response
            ");
            let channel = app.ensure_thread_channel(other);
            let snapshot = channel.store.lock().await.snapshot();
            app.render_thread_snapshot(
                &mut tui,
                &mut server,
                other,
                snapshot,
                /*resume_restored_queue*/ false,
            )
            .await?;
            drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
            assert_eq!(rendered_responses(&app), live_responses);
            assert!(!rendered_transcript(&app).contains("::git-st"));
            assert!(!rendered_transcript(&app).contains("::git-pu"));
            assert_eq!(
                app.chat_widget.last_agent_markdown_text(),
                Some("Canonical final response")
            );
        }
    }

    assert_eq!(app.chat_widget.queued_user_message_texts(), ["same text"]);
    assert!(
        app.chat_widget
            .capture_thread_input_state()
            .is_some_and(|input| input.has_unconfirmed_messages())
    );
    app.chat_widget.handle_server_notification(
        completed(original, turn_id, user_item(unmatched_id)),
        /*replay_kind*/ None,
    );
    assert!(app.chat_widget.queued_user_message_texts().is_empty());
    let finish_recovery =
        async |app: &mut App, tui: &mut tui::Tui, server: &mut AppServerSession, events: &mut _| {
            if finish_cloud_phase(app, tui, server).await? {
                finish_cloud_phase(app, tui, server).await?;
            }
            drain_app_events(app, tui, server, events).await
        };
    let item = agent_item("missed-item", "Missed response", None);
    let missed = completed(original, "missed-turn", item);
    let lost_stream = || crate::app_server_session::AppServerSessionEvent {
        backend_id,
        event: cloud_stream_loss(original, /*will_retry*/ true),
    };
    app.chat_widget
        .apply_external_edit("Unconfirmed prompt".into());
    app.chat_widget.handle_key_event(KeyCode::Enter.into());
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
    let queued = app.chat_widget.queued_user_message_texts();
    assert_eq!(queued, ["Unconfirmed prompt"]);
    for notification in [
        missed.clone(),
        turn_started_notification(original, "ongoing"),
        agent_message_delta_notification(original, "ongoing", "first", "Earlier response draft"),
    ] {
        app.enqueue_thread_notification(original, notification)
            .await?;
        let event = app.pop_active_thread_event().unwrap();
        app.handle_thread_event_now(event);
    }
    app.enqueue_thread_notification(
        original,
        agent_message_delta_notification(original, "ongoing", "active-item", "Live response"),
    )
    .await?;
    tokio::time::pause();
    let outage_started = tokio::time::Instant::now();
    app.handle_backend_event(&server, lost_stream()).await;
    finish_recovery(&mut app, &mut tui, &mut server, &mut events).await?;
    assert!(outage_started.elapsed() > Duration::from_secs(/*secs*/ 15));
    assert!(app.reconnect.cloud_resume.is_some());
    let replies = app.chat_widget.streamed_answers();
    assert_eq!(replies["active-item"].1, "Live response");
    tokio::time::resume();
    resume_pending.await?;
    assert!(app.chat_widget.thread_stream_disconnected);
    app.chat_widget
        .handle_key_event(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT));
    for (title, text) in QUESTION_TITLES.into_iter().zip(["west", "small"]) {
        assert!(render_bottom_popup(&app.chat_widget, /*width*/ 80).contains(title));
        app.chat_widget.handle_paste(text.into());
        app.chat_widget.handle_key_event(KeyCode::Enter.into());
    }
    let queued = app.chat_widget.queued_user_message_texts();
    assert_eq!(queued.len(), 2);
    assert_eq!(
        crate::async_question_reply::display_text(&queued[1]).as_deref(),
        Some("> Region?\n\nwest\n\n> Size?\n\nsmall")
    );
    app.handle_app_server_event(
        &server,
        AppServerEvent::ThreadStreamReconnected(original.to_string()),
    )
    .await;
    assert!(app.chat_widget.thread_stream_disconnected);
    app.chat_widget
        .apply_external_edit("Queued during recovery".into());
    app.chat_widget.handle_key_event(KeyCode::Enter.into());
    app.chat_widget
        .apply_external_edit("Keep this draft".into());
    release_resume.send(()).unwrap();
    finish_recovery(&mut app, &mut tui, &mut server, &mut events).await?;
    assert!(!app.chat_widget.thread_stream_disconnected);
    assert!(app.chat_widget.is_task_running_for_test());
    assert_snapshot!(rendered_responses(&app), @"
    • Canonical response
    • Missed response
    • Earlier response draft
    • Live response
    ");
    assert_eq!(
        app.chat_widget.queued_user_message_texts(),
        ["Unconfirmed prompt", "Queued during recovery"]
    );
    let draft = match prefix {
        None => "Keep this draft\n\n> Size?\n\nsmall",
        Some(_) => "Keep this draft",
    };
    assert_eq!(app.chat_widget.composer_text_with_pending(), draft);
    for duplicate in [
        turn_started_notification(original, turn_id),
        completed(original, turn_id, user_item(confirmed_id)),
        turn_completed_notification(original, turn_id, TurnStatus::Completed),
    ] {
        app.enqueue_thread_notification(original, duplicate).await?;
    }
    assert!(!app.has_queued_thread_events());
    assert!(app.chat_widget.is_task_running_for_test());

    assert!(!app.chat_widget.needs_question_answer_history());
    for event in [
        ServerNotification::ItemStarted(ItemStartedNotification::new(
            original.to_string(),
            "ongoing".into(),
            agent_item("active-item", "Live response", None),
            /*started_at_ms*/ 1,
        )),
        agent_message_delta_notification(original, "ongoing", "active-item", "Live response"),
        agent_message_delta_notification(original, "ongoing", "active-item", " continues"),
    ] {
        app.enqueue_thread_notification(original, event).await?;
    }
    app.handle_backend_event(&server, lost_stream()).await;
    finish_recovery(&mut app, &mut tui, &mut server, &mut events).await?;
    assert_snapshot!(rendered_responses(&app), @"
    • Canonical response
    • Missed response
    • Earlier response
    • Live responseLive response continues
    ");
    assert!(app.chat_widget.needs_question_answer_history());
    assert_eq!(
        app.chat_widget.last_agent_markdown_text(),
        Some("Live responseLive response continues")
    );

    for notification in [
        ServerNotification::ItemStarted(ItemStartedNotification::new(
            original.to_string(),
            turn_id.into(),
            stored.clone(),
            /*started_at_ms*/ 1,
        )),
        agent_message_delta_notification(original, turn_id, "stored-item", "Canonical response"),
        completed(original, turn_id, stored),
        missed,
        completed(
            original,
            "ongoing",
            agent_item("active-item", "Final live response", None),
        ),
        turn_completed_notification(original, "ongoing", TurnStatus::Completed),
        turn_started_notification(original, "later-turn"),
        agent_message_delta_notification(original, "later-turn", "later-item", "New response"),
    ] {
        app.enqueue_thread_notification(original, notification)
            .await?;
        let event = app.pop_active_thread_event().unwrap();
        app.handle_thread_event_now(event);
    }
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
    assert_snapshot!(rendered_responses(&app), @"
    • Canonical response
    • Missed response
    • Earlier response
    • Final live response
    ");
    let replies = app.chat_widget.streamed_answers();
    assert_eq!(replies["later-item"].1, "New response");
    assert!(
        !std::iter::from_fn(|| ops.try_recv().ok()).any(|op| matches!(op, Op::UserTurn { .. }))
    );
    app.chat_widget.cloud_picker_selection = Some(CloudModelSelection {
        model: "accepted-cloud-model".into(),
        effort: Some(ReasoningEffortConfig::High),
    });
    app.chat_widget.set_service_tier(Some("priority".into()));
    const LOCAL_NOTICE: &str = "Local notice before reconnect";
    const FOLLOW_UP: &str = "Wait for my model choice";
    app.local_settings.transcript_mode = crate::transcript_mode::TranscriptMode::Terminal;
    app.transcript_reflow.clear_pending_reflow();
    app.insert_history_cell(
        &mut tui,
        Box::new(history_cell::new_visible_warning_event(LOCAL_NOTICE.into())),
    );
    assert!(!app.transcript_reflow.has_pending_reflow());
    assert_eq!(rendered_transcript(&app).matches(LOCAL_NOTICE).count(), 1);
    let model_row = |chat: &ChatWidget| {
        render_bottom_popup(chat, /*width*/ 100)
            .lines()
            .find(|row| row.contains('›'))
            .expect("highlighted model")
            .trim()
            .to_owned()
    };
    let highlighted = if prefix.is_some() {
        for _ in 0..2 {
            app.chat_widget.apply_external_edit(String::new());
            app.chat_widget
                .handle_key_event(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT));
        }
        assert!(app.chat_widget.queued_user_message_texts().is_empty());
        app.chat_widget.queue_user_message_with_options(
            FOLLOW_UP.to_string().into(),
            crate::bottom_pane::QueuedInputAction::Plain,
            Vec::new(),
        );
        app.chat_widget
            .clear_account_models(/*except_provider*/ None);
        app.chat_widget
            .dispatch_command(crate::slash_command::SlashCommand::Model);
        let request = std::iter::from_fn(|| events.try_recv().ok())
            .find_map(|event| match event {
                AppEvent::FetchModels { request_id } => Some(request_id),
                _ => None,
            })
            .expect("model catalog request");
        let presets = ["Choice A", "Choice B"].map(|name| {
            let mut preset = crate::test_support::TEST_MODEL_PRESETS[0].clone();
            preset.model = name.into();
            preset.display_name = name.into();
            preset.show_in_picker = true;
            preset
        });
        app.chat_widget
            .on_models_loaded(request, Ok(presets.into()));
        let first = model_row(&app.chat_widget);
        app.chat_widget.handle_key_event(KeyCode::Down.into());
        let second = model_row(&app.chat_widget);
        assert_ne!(first, second);
        Some(second)
    } else {
        app.chat_widget
            .dispatch_command(crate::slash_command::SlashCommand::Rename);
        app.chat_widget.handle_paste("Half-written name".into());
        assert!(render_bottom_popup(&app.chat_widget, /*width*/ 100).contains("Half-written name"));
        None
    };
    app.handle_backend_event(&server, lost_stream()).await;
    finish_recovery(&mut app, &mut tui, &mut server, &mut events).await?;
    assert!(!app.chat_widget.thread_stream_disconnected);
    assert!(!app.chat_widget.is_task_running_for_test());
    assert_eq!(rendered_transcript(&app).matches(LOCAL_NOTICE).count(), 1);
    assert!(!app.transcript_reflow.has_pending_reflow());
    if let Some(highlighted) = highlighted {
        assert_eq!(model_row(&app.chat_widget), highlighted);
        assert_eq!(app.chat_widget.queued_user_message_texts(), [FOLLOW_UP]);
        assert!(follow_ups.try_recv().is_err());
        app.chat_widget.handle_key_event(KeyCode::Esc.into());
        drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
        assert_eq!(std::iter::from_fn(|| follow_ups.try_recv().ok()).count(), 1);
    } else {
        assert!(render_bottom_popup(&app.chat_widget, /*width*/ 100).contains("Half-written name"));
        app.chat_widget.handle_key_event(KeyCode::Esc.into());
    }
    let selection = app.chat_widget.cloud_picker_selection.as_ref().unwrap();
    assert_eq!(
        (selection.model.as_str(), selection.effort.as_ref()),
        ("accepted-cloud-model", Some(&ReasoningEffortConfig::High))
    );
    let tier = app.chat_widget.configured_service_tier();
    assert_eq!(tier.as_deref(), Some("priority"));
    assert!(rendered_responses(&app).contains(FINISHED));
    assert!(rendered_responses(&app).contains("Earlier response\n"));
    for notification in [
        turn_started_notification(original, "last"),
        agent_message_delta_notification(original, "last", "tail", "Unfinished response"),
    ] {
        app.enqueue_thread_notification(original, notification)
            .await?;
    }
    app.chat_widget
        .apply_external_edit("Keep this draft".into());
    app.handle_backend_event(&server, lost_stream()).await;
    finish_recovery(&mut app, &mut tui, &mut server, &mut events).await?;
    assert!(rendered_responses(&app).ends_with("• Unfinished response"));
    let notice = app.transcript_cells.last().unwrap();
    let error = notice.display_lines(/*width*/ 80);
    app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(KeyCode::Enter.into()))
        .await?;
    assert_snapshot!(format!("Disconnected: {}\n{}\nComposer: {}", app.chat_widget.thread_stream_disconnected, lines_to_single_string(&error), app.chat_widget.composer_text_with_pending()), @"
    Disconnected: true
    ■ Cloud access expired
    Composer: Keep this draft
    ");
    // Use the regular Command Center Enter action to open a task whose history fails.
    app.backend_registry.observe(backend_id, failed);
    app.threads
        .overview
        .threads
        .insert(failed, Some(failed_row.clone()));
    let view = app.agents_overview_view(vec![failed_row], Some(failed));
    app.agents_overview.visible_thread_ids = view.thread_ids();
    app.chat_widget.show_bottom_pane_view(Box::new(view));
    while events.try_recv().is_ok() {}
    app.chat_widget.handle_key_event(KeyCode::Enter.into());
    Box::pin(app.handle_event(&mut tui, &mut server, events.try_recv()?)).await?;
    let AppEvent::ResumeBackendSession(target) = events.try_recv()? else {
        color_eyre::eyre::bail!("Enter must use the owner-routed resume path");
    };
    assert_eq!((target.backend_id, target.thread_id), (backend_id, failed));
    let mut backends = crate::app::backend_sessions::BackendSessions::from_initial(server, vec![]);
    app.resume_backend_session(&mut tui, &mut backends, target)
        .await?;
    assert_eq!(app.selected_backend_id(), backend_id);
    assert_eq!(app.chat_widget.thread_id(), Some(original));
    assert_eq!(
        app.chat_widget.composer_text_with_pending(),
        "Keep this draft"
    );
    backends.shutdown().await?;
    assert_eq!(
        serve.await?,
        [other, original, original, original, original].map(|id| id.to_string())
    );
    Ok(())
}

#[tokio::test]
async fn conventional_steer_defers_review_and_holds_a_lost_reply() -> Result<()> {
    use codex_app_server_client::CloudOperation;
    use codex_app_server_protocol::ItemCompletedNotification;
    use codex_app_server_protocol::NonSteerableTurnKind;

    for review_active in [true, false] {
        let (mut app, _events, mut ops) = make_test_app_with_channels().await;
        let id = ThreadId::new();
        app.enqueue_primary_thread_session(
            test_thread_session(id, app.config.cwd.to_path_buf()),
            Vec::new(),
        )
        .await?;
        let turn_id = "active";
        app.ensure_thread_channel(id)
            .store
            .lock()
            .await
            .set_active_turn_id(turn_id.into());
        app.chat_widget.handle_server_notification(
            turn_started_notification(id, turn_id),
            /*replay_kind*/ None,
        );
        app.chat_widget.apply_external_edit("first".into());
        app.chat_widget.handle_key_event(KeyCode::Enter.into());
        let mut op = next_user_turn_op(&mut ops);
        let Op::UserTurn {
            client_user_message_id,
            selected_cloud_threads,
            items,
            ..
        } = &mut op
        else {
            unreachable!();
        };
        // A held steer and an unbound link cannot authorize a Cloud read.
        let target = ThreadId::new();
        selected_cloud_threads.push(target);
        let pasted = ThreadId::new();
        let link = format!("[@plan](thread://cloud/{target})");
        let span = codex_app_server_protocol::ByteRange {
            start: 0,
            end: link.len(),
        };
        let selected = codex_app_server_protocol::TextElement::new(span, Some("@plan".into()));
        items.push(UserInput::Text {
            text: format!("{link} [@pasted](thread://cloud/{pasted})"),
            text_elements: vec![selected],
        });
        let (client_id, input) = (Some(client_user_message_id.clone()), items.clone());
        if review_active {
            app.chat_widget.apply_external_edit("second".into());
            app.chat_widget.handle_key_event(KeyCode::Tab.into());
        }

        let (client, mut commands, _server_events) =
            codex_app_server_client::CloudClient::channel(/*capacity*/ 1);
        let mut server = AppServerSession::new(
            crate::backend_id::BackendId::new(),
            codex_app_server_client::AppServerClient::Cloud(client),
            crate::ThreadParamsMode::Embedded,
        );
        let (result, ()) = tokio::join!(app.submit_thread_op(&mut server, id, op), async {
            let command = commands.recv().await.unwrap();
            let CloudOperation::Request(request) = command.operation else {
                panic!("expected conventional steer");
            };
            let ClientRequest::TurnSteer { params, .. } = *request else {
                panic!("expected turn/steer");
            };
            assert_eq!(params.expected_turn_id, turn_id);
            assert_eq!(
                (params.client_user_message_id, params.input),
                (client_id.clone(), input.clone())
            );
            if review_active {
                let message = "cannot steer a review turn";
                let error = AppServerTurnError {
                    message: message.into(),
                    codex_error_info: Some(AppServerCodexErrorInfo::ActiveTurnNotSteerable {
                        turn_kind: NonSteerableTurnKind::Review,
                    }),
                    additional_details: None,
                    misalignment: None,
                };
                command
                    .response
                    .send(Ok(Err(JSONRPCErrorError {
                        code: -32600,
                        message: message.into(),
                        data: Some(serde_json::to_value(error).unwrap()),
                    })))
                    .unwrap();
            }
        });
        result?;
        let store = Arc::clone(&app.ensure_thread_channel(id).store);
        assert!(!store.lock().await.cloud_reads.contains(target));
        if review_active {
            assert_eq!(
                app.chat_widget.queued_user_message_texts(),
                ["first", "second"]
            );
            assert_eq!(
                app.active_turn_id_for_thread(id).await.as_deref(),
                Some(turn_id)
            );
        } else {
            app.chat_widget.handle_server_notification(
                turn_completed_notification(id, turn_id, TurnStatus::Interrupted),
                /*replay_kind*/ None,
            );
            assert_eq!(app.chat_widget.composer_text_with_pending(), "");
            for received in [
                None,
                Some(uuid::Uuid::new_v4().to_string()),
                client_id.clone(),
            ] {
                let confirmed = received == client_id;
                assert_eq!(app.chat_widget.queued_user_message_texts(), ["first"]);
                let user_message_completed =
                    ServerNotification::ItemCompleted(ItemCompletedNotification::new(
                        id.to_string(),
                        turn_id.into(),
                        ThreadItemPayload::UserMessage {
                            id: format!("user-item-{received:?}"),
                            client_id: received,
                            content: input.clone(),
                        },
                        /*started_at_ms*/ None,
                        /*completed_at_ms*/ 1,
                    ));
                let mut history = store.lock().await;
                history.attachment_prefix = Some(history.buffer.len());
                history.push_notification_ref(&user_message_completed);
                assert_eq!(history.cloud_reads.contains(target), confirmed);
                history.set_turns(Vec::new());
                history.rebase_buffer_after_session_refresh();
                assert_eq!(history.cloud_reads.contains(target), confirmed);
                assert!(!history.cloud_reads.contains(pasted));
                app.chat_widget
                    .handle_server_notification(user_message_completed, /*replay_kind*/ None);
            }
            assert!(app.chat_widget.queued_user_message_texts().is_empty());
        }
        assert!(commands.try_recv().is_err());
        assert!(
            !std::iter::from_fn(|| ops.try_recv().ok()).any(|op| matches!(op, Op::UserTurn { .. }))
        );
    }
    Ok(())
}

#[tokio::test]
async fn queued_start_rejection_restores_the_draft() -> Result<()> {
    use crate::ThreadParamsMode;
    use codex_app_server_client::CloudOperation;

    for (mode, code, message) in [
        (ThreadParamsMode::Embedded, -32600, "input was rejected"),
        (ThreadParamsMode::Embedded, -32001, "server overloaded"),
        (
            ThreadParamsMode::Cloud,
            -32602,
            "Prepare local images before sending them to Cloud.",
        ),
    ] {
        let (mut app, _events, mut ops) = make_test_app_with_channels().await;
        let id = ThreadId::new();
        app.enqueue_primary_thread_session(
            test_thread_session(id, app.config.cwd.to_path_buf()),
            Vec::new(),
        )
        .await?;
        app.chat_widget.handle_server_notification(
            turn_started_notification(id, "before-queue"),
            /*replay_kind*/ None,
        );
        app.chat_widget.apply_external_edit("queued draft".into());
        app.chat_widget.handle_key_event(KeyCode::Tab.into());
        app.chat_widget.handle_server_notification(
            turn_completed_notification(id, "before-queue", TurnStatus::Completed),
            /*replay_kind*/ None,
        );
        let op = next_user_turn_op(&mut ops);
        let Op::UserTurn {
            cloud_submission: crate::app_command::CloudSubmissionIntent::StartIfIdle,
            client_user_message_id,
            items,
            ..
        } = &op
        else {
            panic!("expected the deferred draft");
        };
        let expected = (Some(client_user_message_id.clone()), items.clone());
        let (client, mut commands, _server_events) =
            codex_app_server_client::CloudClient::channel(/*capacity*/ 1);
        let mut server = AppServerSession::new(
            crate::backend_id::BackendId::new(),
            codex_app_server_client::AppServerClient::Cloud(client),
            mode,
        );
        let (result, ()) = tokio::join!(app.submit_thread_op(&mut server, id, op), async {
            let command = commands.recv().await.unwrap();
            let CloudOperation::Request(request) = command.operation else {
                panic!("queued draft must use typed turn/start");
            };
            let ClientRequest::TurnStart { params, .. } = *request else {
                panic!("expected turn/start");
            };
            assert_eq!((params.client_user_message_id, params.input), expected);
            command
                .response
                .send(Ok(Err(JSONRPCErrorError {
                    code,
                    message: message.into(),
                    data: None,
                })))
                .unwrap();
        });
        result?;
        assert_eq!(app.chat_widget.composer_text_with_pending(), "queued draft");
        assert!(app.chat_widget.queued_user_message_texts().is_empty());
        assert!(commands.try_recv().is_err());
    }
    Ok(())
}

pub(super) type RecordedRequests = Arc<Mutex<Vec<JSONRPCRequest>>>;
pub(super) type RecordingAppServer = (AppServerSession, RecordedRequests, JoinHandle<Result<()>>);

fn is_recording_client_disconnect(error: &WebSocketError) -> bool {
    match error {
        WebSocketError::Protocol(ProtocolError::ResetWithoutClosingHandshake) => true,
        WebSocketError::Io(error) => matches!(
            error.kind(),
            std::io::ErrorKind::BrokenPipe
                | std::io::ErrorKind::ConnectionReset
                | std::io::ErrorKind::ConnectionAborted
        ),
        _ => false,
    }
}

#[tokio::test]
async fn daybreak_refusal_switch_changes_only_the_offered_thread_without_resending() -> Result<()> {
    use crate::chatwidget::tests::helpers::set_test_model_catalog;
    use crate::test_support::DAYBREAK_PROGRAMS;
    use codex_protocol::turn_input::CyberAccessProgram;

    let (mut app, mut events, _ops) = make_test_app_with_channels().await;
    app.config.model = Some("gpt-5.5".into());
    let (mut server, requests, proxy) = start_recording_app_server(
        &app.config,
        /*blocked_thread_list*/ None,
        /*failed_thread_name*/ None,
    )
    .await?;
    let started = server.start_thread(&app.config).await?;
    let thread_id = started.session.thread_id;
    let mut missing = started.session.clone();
    missing.thread_id = ThreadId::new();
    let missing_id = missing.thread_id;
    app.bind_thread_view(Some(missing_id));
    app.chat_widget.handle_thread_session_quiet(missing);
    app.chat_widget.update_account_state(
        /*status_account_display*/ None, /*plan_type*/ None,
        /*has_chatgpt_account*/ true, /*has_codex_backend_auth*/ true,
    );
    let mut current = crate::test_support::TEST_MODEL_PRESETS[0].clone();
    current.model = app.chat_widget.current_model().to_owned();
    let mut target = current.clone();
    target.model = "gpt-5.6-terra".into();
    target.model_specialty = None;
    target.show_in_picker = true;
    target.available_access_programs = Some(DAYBREAK_PROGRAMS.clone());
    let mut standard = DAYBREAK_PROGRAMS.clone();
    standard.cyber = vec![CyberAccessProgram::Standard];
    current.available_access_programs = Some(standard);
    set_test_model_catalog(&mut app.chat_widget, vec![current.clone(), target.clone()]);
    let defaults = recorded_params(&requests, "config/batchWrite");
    app.switch_to_daybreak_model(&mut server, thread_id, target.model.clone())
        .await;
    assert_eq!(app.chat_widget.current_model(), current.model);
    assert!(!app.chat_widget.daybreak_enabled);
    while events.try_recv().is_ok() {}
    app.switch_to_daybreak_model(&mut server, missing_id, target.model.clone())
        .await;
    assert!(next_history_message(&mut events).contains("Failed to read the thread"));
    assert_eq!(app.chat_widget.current_model(), current.model);
    assert!(!app.chat_widget.daybreak_enabled);

    app.bind_thread_view(Some(thread_id));
    app.chat_widget.handle_thread_session_quiet(started.session);
    app.switch_to_daybreak_model(&mut server, thread_id, target.model.clone())
        .await;
    assert_eq!(app.chat_widget.current_model(), target.model);
    assert_eq!(
        app.daybreak_program_for_turn(thread_id, &target.model),
        Ok(Some(CyberAccessProgram::DaybreakBlue))
    );
    assert_eq!(
        server
            .thread_read(thread_id, /*include_turns*/ false)
            .await?
            .daybreak_enabled,
        Some(true)
    );
    assert_eq!(recorded_params(&requests, "config/batchWrite"), defaults);
    assert!(recorded_params(&requests, "turn/start").is_empty());
    server.shutdown().await?;
    proxy.await??;
    Ok(())
}

#[tokio::test]
async fn daybreak_command_persists_and_confirms_each_selection() -> Result<()> {
    use codex_protocol::openai_models::ModelAccessPrograms;
    use codex_protocol::turn_input::CyberAccessProgram;

    let (mut app, mut events, mut ops) = make_test_app_with_channels().await;
    let (mut server, requests, proxy) = start_recording_app_server(
        &app.config,
        /*blocked_thread_list*/ None,
        /*failed_thread_name*/ None,
    )
    .await?;
    let mut enabled_config = app.config.clone();
    enabled_config.daybreak_enabled = true;
    let startup = crate::app_server_session::start_thread_with_request_handle(
        server.request_handle(),
        &app.local_settings,
        enabled_config.clone(),
        crate::app_server_session::ThreadParamsMode::Embedded,
        /*remote_cwd_override*/ None,
        server.thread_tool_transport(),
        crate::app_server_session::StartupLaunchChoices::default(),
    )
    .await?;
    assert!(startup.session.daybreak_enabled);
    enabled_config.ephemeral = true;
    let ephemeral = server.start_thread(&enabled_config).await?;
    assert!(ephemeral.session.daybreak_enabled);
    let starts = recorded_params(&requests, "thread/start");
    assert_eq!(starts[0]["daybreakEnabled"], true);
    assert!(starts[1]["daybreakEnabled"].is_null());

    let started = server.start_thread(&app.config).await?;
    let thread_id = started.session.thread_id;
    app.bind_thread_view(Some(thread_id));
    app.chat_widget.handle_thread_session_quiet(started.session);
    app.chat_widget.update_account_state(
        /*status_account_display*/ None, /*plan_type*/ None,
        /*has_chatgpt_account*/ true, /*has_codex_backend_auth*/ true,
    );
    app.chat_widget.open_model_popup();
    let request_id = std::iter::from_fn(|| events.try_recv().ok())
        .find_map(|event| match event {
            AppEvent::FetchModels { request_id } => Some(request_id),
            _ => None,
        })
        .expect("model catalog request");
    let mut model = crate::test_support::TEST_MODEL_PRESETS[0].clone();
    model.model = app.chat_widget.current_model().to_string();
    model.available_access_programs = Some(ModelAccessPrograms {
        daybreak_availability: Default::default(),
        has_unknown_cyber_programs: false,
        cyber: vec![
            CyberAccessProgram::Standard,
            CyberAccessProgram::DaybreakBlue,
        ],
    });
    let mut unsupported_model = model.clone();
    unsupported_model.model = "standard-only".into();
    unsupported_model.available_access_programs = Some(ModelAccessPrograms {
        daybreak_availability: Default::default(),
        has_unknown_cyber_programs: false,
        cyber: vec![CyberAccessProgram::Standard],
    });
    app.chat_widget
        .on_models_loaded(request_id, Ok(vec![model, unsupported_model]));
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Esc));

    let mut tui = crate::tui::test_support::make_test_tui()?;
    let mut confirmations = Vec::new();
    for enabled in [true, false] {
        app.chat_widget.insert_str("/daybreak");
        app.chat_widget
            .handle_key_event(KeyEvent::from(KeyCode::Esc));
        app.chat_widget
            .handle_key_event(KeyEvent::from(KeyCode::Enter));
        let selection = std::iter::from_fn(|| events.try_recv().ok())
            .find(|event| matches!(event, AppEvent::PersistDaybreakSelection { .. }))
            .expect("Daybreak selection event");
        app.handle_event(&mut tui, &mut server, selection).await?;
        confirmations.push(next_history_message(&mut events));
        assert_eq!(
            server
                .thread_read(thread_id, /*include_turns*/ false)
                .await?
                .daybreak_enabled,
            Some(enabled)
        );
        assert_eq!(app.config.daybreak_enabled, enabled);
        let writes = recorded_params(&requests, "config/batchWrite");
        let edit = &writes.last().expect("config write")["edits"][0];
        assert_eq!(edit["keyPath"], "daybreak");
        assert_eq!(edit["value"], enabled);
    }
    insta::assert_snapshot!("daybreak_toggle_confirmations", confirmations.join("\n\n"));

    app.chat_widget.set_daybreak_enabled(/*enabled*/ true);
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Esc));
    app.chat_widget
        .apply_external_edit("side prompt".to_string());
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Enter));
    let turn = next_user_turn_op(&mut ops);
    let mut unsupported_turn = turn.clone();
    let Op::UserTurn { model, .. } = &mut unsupported_turn else {
        unreachable!("expected user turn");
    };
    *model = "standard-only".into();
    while events.try_recv().is_ok() {}
    app.submit_thread_op(&mut server, thread_id, unsupported_turn.clone())
        .await?;
    assert!(recorded_params(&requests, "turn/start").is_empty());
    assert!(next_history_message(&mut events).contains("Daybreak support for model standard-only"));

    app.chat_widget
        .set_side_conversation_active(/*active*/ true);
    app.submit_thread_op(&mut server, thread_id, turn.clone())
        .await?;
    app.chat_widget
        .set_side_conversation_active(/*active*/ false);
    app.submit_thread_op(&mut server, thread_id, turn.clone())
        .await?;
    let background_thread_id = server.start_thread(&app.config).await?.session.thread_id;
    app.threads.side_threads.insert(
        background_thread_id,
        crate::app::side::SideThreadState::new(thread_id),
    );
    app.submit_thread_op(&mut server, background_thread_id, turn.clone())
        .await?;
    let turns = recorded_params(&requests, "turn/start");
    assert_eq!(turns.len(), 3);
    assert_eq!(turns[0]["cyberAccessProgram"], "standard");
    assert_eq!(turns[1]["cyberAccessProgram"], "daybreakBlue");
    assert_eq!(turns[2]["cyberAccessProgram"], "standard");
    app.chat_widget
        .set_feature_enabled(Feature::CliDaybreak, /*enabled*/ false);
    for target in [thread_id, background_thread_id] {
        app.submit_thread_op(&mut server, target, turn.clone())
            .await?;
    }
    let turns = recorded_params(&requests, "turn/start");
    assert!(turns[3]["cyberAccessProgram"].is_null());
    assert!(turns[4]["cyberAccessProgram"].is_null());
    app.chat_widget
        .set_feature_enabled(Feature::CliDaybreak, /*enabled*/ true);
    app.chat_widget.set_daybreak_enabled(/*enabled*/ true);
    app.chat_widget
        .set_feature_enabled(Feature::ApiKeyCyberAccessPrograms, /*enabled*/ false);
    let mut models = app.chat_widget.model_catalog().models().to_vec();
    for (name, cyber) in [
        ("red", vec![CyberAccessProgram::DaybreakRed]),
        ("empty", vec![]),
    ] {
        models.push(ModelPreset {
            model: name.into(),
            available_access_programs: Some(ModelAccessPrograms {
                cyber,
                daybreak_availability: Default::default(),
                has_unknown_cyber_programs: false,
            }),
            ..models[0].clone()
        });
    }
    app.chat_widget.update_account_state(
        Some(crate::status::StatusAccountDisplay::ApiKey),
        /*plan_type*/ None,
        /*has_chatgpt_account*/ false,
        /*has_codex_backend_auth*/ false,
    );
    assert!(!app.chat_widget.daybreak_enabled);
    let request_id = std::iter::from_fn(|| events.try_recv().ok())
        .filter_map(|event| match event {
            AppEvent::FetchModels { request_id } => Some(request_id),
            _ => None,
        })
        .last()
        .expect("account model refresh");
    let next_disable = |events: &mut tokio::sync::mpsc::UnboundedReceiver<_>| {
        std::iter::from_fn(|| events.try_recv().ok())
            .find(|event| matches!(event, AppEvent::DisableUnavailableDaybreak { .. }))
    };
    // A switch during discovery must wait for the current account's catalog.
    app.chat_widget
        .set_feature_enabled(Feature::ApiKeyCyberAccessPrograms, /*enabled*/ true);
    app.chat_widget.set_daybreak_enabled(/*enabled*/ true);
    let original_model = app.chat_widget.current_model().to_owned();
    app.chat_widget.set_model("standard-only");
    assert!(next_disable(&mut events).is_none());
    assert!(app.chat_widget.on_models_loaded(request_id, Ok(models)));
    assert!(matches!(next_disable(&mut events),
        Some(AppEvent::DisableUnavailableDaybreak { thread_id: id, model })
            if id == thread_id && model == "standard-only"
    ));
    for model in ["red", "empty", "unlisted", &original_model] {
        app.chat_widget.set_model(model);
    }
    assert!(next_disable(&mut events).is_none());
    for (cli_daybreak, api_key_cyber_access_programs, enabled) in [
        (false, false, true),
        (false, true, true),
        (true, false, true),
        (true, true, true),
        (true, true, false),
    ] {
        app.chat_widget
            .set_feature_enabled(Feature::CliDaybreak, cli_daybreak);
        app.chat_widget.set_feature_enabled(
            Feature::ApiKeyCyberAccessPrograms,
            api_key_cyber_access_programs,
        );
        app.chat_widget.set_daybreak_enabled(enabled);
        app.submit_thread_op(&mut server, thread_id, turn.clone())
            .await?;
    }
    let turns = recorded_params(&requests, "turn/start");
    assert_eq!(
        turns[5..]
            .iter()
            .map(|turn| turn["cyberAccessProgram"].as_str())
            .collect::<Vec<_>>(),
        vec![None, None, None, Some("daybreakBlue"), Some("standard")]
    );
    while events.try_recv().is_ok() {}

    let missing_thread_id = ThreadId::new();
    app.bind_thread_view(Some(missing_thread_id));
    assert!(
        !app.persist_daybreak_selection(&mut server, missing_thread_id, /*enabled*/ true)
            .await
    );
    assert!(next_history_message(&mut events).contains("Failed to read the thread"));
    assert!(!app.chat_widget.daybreak_enabled);
    assert!(!app.config.daybreak_enabled);

    app.bind_thread_view(Some(thread_id));
    app.persist_daybreak_selection(&mut server, thread_id, /*enabled*/ true)
        .await;
    assert!(next_history_message(&mut events).contains("Daybreak on"));
    let defaults = recorded_params(&requests, "config/batchWrite");
    app.chat_widget.set_model("standard-only");
    let disable = next_disable(&mut events).expect("model switch disables Daybreak");
    assert!(app.chat_widget.daybreak_enabled);
    app.handle_event(&mut tui, &mut server, disable).await?;
    let warning = next_history_message(&mut events);
    insta::assert_snapshot!("daybreak_model_switch_warning", warning);
    assert_eq!(
        server
            .thread_read(thread_id, /*include_turns*/ false)
            .await?
            .daybreak_enabled,
        Some(false)
    );
    assert!(app.config.daybreak_enabled);
    assert_eq!(recorded_params(&requests, "config/batchWrite"), defaults);
    app.submit_thread_op(&mut server, thread_id, unsupported_turn)
        .await?;
    assert_eq!(
        recorded_params(&requests, "turn/start")[turns.len()]["cyberAccessProgram"],
        "standard"
    );
    app.chat_widget.set_model(&original_model);
    assert!(!app.chat_widget.daybreak_enabled);
    app.chat_widget.set_model("red");
    while events.try_recv().is_ok() {}
    app.chat_widget
        .dispatch_command(crate::slash_command::SlashCommand::Daybreak);
    insta::assert_snapshot!(
        next_history_message(&mut events),
        @"• red requires Daybreak. Use /model to choose a model with Standard access."
    );
    assert!(
        !std::iter::from_fn(|| events.try_recv().ok())
            .any(|event| matches!(event, AppEvent::PersistDaybreakSelection { .. }))
    );
    let mut required_turn = turn;
    let Op::UserTurn { model, .. } = &mut required_turn else {
        unreachable!("expected user turn");
    };
    *model = "red".into();
    let before = recorded_params(&requests, "turn/start");
    app.chat_widget
        .set_side_conversation_active(/*active*/ true);
    app.submit_thread_op(&mut server, thread_id, required_turn.clone())
        .await?;
    insta::assert_snapshot!(
        next_history_message(&mut events),
        @"■ red requires Daybreak. Side chats need a model with Standard access."
    );
    app.chat_widget
        .set_side_conversation_active(/*active*/ false);
    app.submit_thread_op(&mut server, background_thread_id, required_turn.clone())
        .await?;
    assert_eq!(recorded_params(&requests, "turn/start"), before);
    app.submit_thread_op(&mut server, thread_id, required_turn)
        .await?;
    assert_eq!(
        recorded_params(&requests, "turn/start").last().unwrap()["cyberAccessProgram"],
        "daybreakRed"
    );
    server.shutdown().await?;
    proxy.await??;
    Ok(())
}

async fn complete_managed_worktree_creation(
    app: &mut App,
    tui: &mut crate::tui::Tui,
    server: &mut AppServerSession,
    events: &mut tokio::sync::mpsc::UnboundedReceiver<AppEvent>,
) -> Result<()> {
    drain_managed_worktree_start(app, server).await;
    assert!(
        app.pending_managed_worktree_creation,
        "checkout task started"
    );
    loop {
        let event = tokio::time::timeout(Duration::from_secs(15), events.recv())
            .await?
            .ok_or_else(|| color_eyre::eyre::eyre!("worktree creation event channel closed"))?;
        if matches!(event, AppEvent::ManagedWorktreeCreated(_)) {
            crate::boxed_future!(app.handle_event(tui, server, event)).await?;
            if let Some(created) = app.pending_managed_worktree_created.take() {
                app.finish_managed_worktree(*created).await;
            }
            if let Some(transition) = app.pending_managed_worktree_transition.take() {
                assert!(app.pending_managed_worktree_attach.is_none());
                if let Err(error) = app
                    .switch_to_managed_worktree(tui, server, *transition)
                    .await
                {
                    app.chat_widget.add_error_message(error.to_string());
                }
                if let Some(attach) = app.pending_managed_worktree_attach.take() {
                    app.attach_working_directory(tui, server, *attach).await;
                }
            }
            return Ok(());
        }
    }
}

#[tokio::test]
async fn returning_from_side_chat_reads_parent_only_when_reattaching() -> Result<()> {
    let (mut app, _home) = make_history_test_app().await?;
    enable_side_retention(&mut app)?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    tui.set_owned_screen(/*owned*/ true)?;
    let (mut server, requests, proxy) = start_recording_app_server(
        &app.config,
        /*blocked_thread_list*/ None,
        /*failed_thread_name*/ None,
    )
    .await?;
    app.bind_test_backend(server.backend_id());
    let started = server.start_thread(&app.config).await?;
    let parent = started.session.thread_id;
    app.enqueue_primary_thread_session(started.session, started.turns)
        .await?;
    let side = server.start_thread(&app.config).await?;
    let child = side.session.thread_id;
    app.threads
        .side_threads
        .insert(child, SideThreadState::new(parent));
    app.ensure_thread_channel(child)
        .store
        .lock()
        .await
        .set_session(side.session, side.turns);

    for needs_reattach in [false, true] {
        app.select_agent_thread(&mut tui, &mut server, child)
            .await?;
        assert_eq!(app.current_displayed_thread_id(), Some(child));
        assert_eq!(
            app.terminal_resume_candidate().await.unwrap().0.thread_id,
            parent
        );
        if needs_reattach {
            app.ensure_thread_channel(parent).mark_replay_only();
            assert!(app.terminal_resume_candidate().await.is_none());
            server
                .thread_set_name(parent, "Saved parent".to_string())
                .await?;
            server
                .thread_settings_update(codex_app_server_protocol::ThreadSettingsUpdateParams {
                    thread_id: parent.to_string(),
                    permissions: Some(":workspace".into()),
                    ..Default::default()
                })
                .await?;
        }
        app.select_agent_thread(&mut tui, &mut server, parent)
            .await?;
        assert_eq!(app.current_displayed_thread_id(), Some(parent));
        if needs_reattach {
            let (session, _) = app.terminal_resume_candidate().await.unwrap();
            assert_eq!(session.thread_name.as_deref(), Some("Saved parent"));
            assert_eq!(
                session
                    .active_permission_profile
                    .as_ref()
                    .map(|p| p.id.as_str()),
                Some(":workspace")
            );
        }
        let reads = recorded_params(&requests, "thread/read");
        assert_eq!(
            reads
                .iter()
                .any(|params| params["threadId"] == parent.to_string()),
            needs_reattach
        );
    }
    server.shutdown().await?;
    proxy.await??;
    Ok(())
}

#[tokio::test]
async fn same_thread_retry_keeps_subscription_and_restores_draft() -> Result<()> {
    let (mut app, codex_home) = make_history_test_app().await?;
    let thread_id = ThreadId::from_string(
        &create_fake_rollout(
            codex_home.path(),
            "2026-01-01T00-00-00",
            "2026-01-01T00:00:00Z",
            "Saved user message",
            Some(app.config.model_provider_id.as_str()),
            /*git_info*/ None,
        )
        .expect("create rollout"),
    )?;
    let path = Some(rollout_path(
        codex_home.path(),
        "2026-01-01T00-00-00",
        &thread_id.to_string(),
    ));
    let (mut app_server, requests, proxy) = start_recording_app_server(
        &app.config,
        /*blocked_thread_list*/ None,
        /*failed_thread_name*/ None,
    )
    .await?;
    let backend_id = app_server.backend_id();
    app.bind_test_backend(app_server.backend_id());
    app.enqueue_primary_thread_session(
        test_thread_session(thread_id, test_path_buf("/tmp/project")),
        Vec::new(),
    )
    .await?;
    app.ensure_thread_channel(thread_id).mark_external_writer();
    app.chat_widget.insert_str("Retained draft");
    app.chat_widget.show_external_writer_thread();
    crate::legacy_core::config::set_project_trust_level(
        app.config.codex_home.as_path(),
        app.config.cwd.as_path(),
        codex_protocol::config_types::TrustLevel::Trusted,
    )
    .map_err(std::io::Error::other)?;
    app.harness_overrides.cwd = Some(app.config.cwd.to_path_buf());
    requests.lock().expect("request recorder lock").clear();
    let mut tui = crate::tui::test_support::make_test_tui()?;
    app.backend_preference_context.local_cwd = None;
    app.resume_target_session(
        &mut tui,
        &mut app_server,
        crate::resume_picker::SessionTarget {
            backend_id,
            path,
            thread_id,
            cwd: None,
            history_mode: None,
        },
    )
    .await?;
    assert_eq!(
        app.backend_preference_context.local_cwd.as_deref(),
        Some(app.chat_widget.config_ref().cwd.as_path()),
    );
    assert_eq!(recorded_params(&requests, "thread/resume").len(), 1);
    assert!(recorded_params(&requests, "thread/unsubscribe").is_empty());
    assert!(!app.chat_widget.is_external_writer_view());
    assert_eq!(
        app.chat_widget.composer_text_with_pending(),
        "Retained draft"
    );
    proxy.abort();
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum HistoryCapabilities {
    Current,
    CurrentWithLiveNotifications,
    LegacyOnly,
    LegacyOnlyUnsupportedVariant,
    FirstTurnPageUnsupported,
    LegacyDynamicToolsAndHistory,
    ForkHydrationFails,
    ReadAfterResumeFails,
    FirstOverviewReadFails,
    ItemsListFails,
    ItemsAndSummaryTurnsFail,
    ThreadListFails,
    ThreadStartFails,
    MismatchedThreadId(ThreadId),
    ThreadStartWhileShuttingDown,
    ThreadStartDuringLegacyShutdown,
    ConfigReadUnsupported(i64),
    MissingDaybreakMetadata,
    ConfigReadFails,
    ConfigRequirementsReadFails,
    LegacyRateLimits,
    LegacyRateLimitsIgnoresThreadId,
    SuperBindingsUnsupported,
}

/// Returns and resets `(thread/loaded/list, thread/read)` request counts.
fn take_backfill_counts(requests: &RecordedRequests) -> (usize, usize) {
    let requests = std::mem::take(&mut *requests.lock().expect("request recorder lock"));
    (
        requests
            .iter()
            .filter(|request| request.method == "thread/loaded/list")
            .count(),
        requests
            .iter()
            .filter(|request| request.method == "thread/read")
            .count(),
    )
}

/// Starts an embedded app server behind a loopback WebSocket proxy that records JSON-RPC methods.
pub(super) async fn start_recording_app_server(
    config: &Config,
    blocked_thread_list: Option<(ThreadId, oneshot::Sender<()>, oneshot::Receiver<()>)>,
    failed_thread_name: Option<&'static str>,
) -> Result<RecordingAppServer> {
    start_recording_app_server_with_history(
        config,
        HistoryCapabilities::Current,
        blocked_thread_list,
        failed_thread_name,
        crate::app_server_session::ThreadParamsMode::Embedded,
        LoaderOverrides::without_managed_config_for_tests(),
    )
    .await
}

pub(super) async fn start_recording_remote_app_server(
    config: &Config,
) -> Result<RecordingAppServer> {
    start_recording_app_server_with_history(
        config,
        HistoryCapabilities::Current,
        /*blocked_thread_list*/ None,
        /*failed_thread_name*/ None,
        crate::app_server_session::ThreadParamsMode::Remote,
        LoaderOverrides::default(),
    )
    .await
}

/// Proxies a real app server while optionally rejecting modern pagination like an older server.
pub(super) async fn start_recording_app_server_with_history(
    config: &Config,
    history_capabilities: HistoryCapabilities,
    blocked_thread_list: Option<(ThreadId, oneshot::Sender<()>, oneshot::Receiver<()>)>,
    failed_thread_name: Option<&'static str>,
    thread_params_mode: crate::app_server_session::ThreadParamsMode,
    loader_overrides: LoaderOverrides,
) -> Result<RecordingAppServer> {
    start_recording_app_server_with_realtime_speech(
        config,
        history_capabilities,
        blocked_thread_list,
        failed_thread_name,
        thread_params_mode,
        RealtimeRequestBehavior::Forward,
        loader_overrides,
    )
    .await
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum RealtimeRequestBehavior {
    Forward,
    AcceptStart,
    AcceptSpeech,
    AcceptSpeechAndStallStop,
}

pub(super) async fn start_recording_realtime_speech_app_server(
    config: &Config,
    realtime_behavior: RealtimeRequestBehavior,
) -> Result<RecordingAppServer> {
    start_recording_app_server_with_realtime_speech(
        config,
        HistoryCapabilities::Current,
        /*blocked_thread_list*/ None,
        /*failed_thread_name*/ None,
        crate::app_server_session::ThreadParamsMode::Embedded,
        realtime_behavior,
        LoaderOverrides::default(),
    )
    .await
}

pub(super) async fn start_recording_app_server_with_realtime_speech(
    config: &Config,
    history_capabilities: HistoryCapabilities,
    mut blocked_thread_list: Option<(ThreadId, oneshot::Sender<()>, oneshot::Receiver<()>)>,
    failed_thread_name: Option<&'static str>,
    thread_params_mode: crate::app_server_session::ThreadParamsMode,
    realtime_behavior: RealtimeRequestBehavior,
    loader_overrides: LoaderOverrides,
) -> Result<RecordingAppServer> {
    let mut embedded = crate::start_embedded_app_server(
        codex_arg0::Arg0DispatchPaths::default(),
        config.clone(),
        Vec::new(),
        loader_overrides,
        /*strict_config*/ false,
        codex_config::CloudConfigBundleLoader::default(),
        codex_feedback::CodexFeedback::new(),
        Arc::new(codex_exec_server::EnvironmentManager::default_for_tests()),
        Default::default(),
        &mut codex_app_server_client::EmbeddedStorage::default(),
    )
    .await?;
    let codex_home = config.codex_home.display().to_string();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let request_sink = Arc::clone(&requests);
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let websocket_url = format!("ws://{}", listener.local_addr()?);
    let proxy = tokio::spawn(async move {
        let (stream, _) = listener.accept().await?;
        let mut websocket = accept_async(stream).await?;
        let mut inventories = usize::from(failed_thread_name == Some("background"));
        let mut reject_detach = false;
        let mut reject_thread_list = history_capabilities == HistoryCapabilities::ThreadListFails;
        let mut reject_overview_read = false;
        loop {
            let frame = tokio::select! {
                frame = websocket.next() => frame,
                event = embedded.next_event() => {
                    let Some(event) = event else { break };
                    if let codex_app_server_client::InProcessServerEvent::ServerNotification(notification) = event
                        && (history_capabilities == HistoryCapabilities::CurrentWithLiveNotifications
                            || matches!(*notification, ServerNotification::ThreadSettingsUpdated(_) | ServerNotification::ConfigWarning(_)))
                    {
                        let result = websocket.send(Message::Text(serde_json::to_string(&notification)?.into())).await;
                        if result.as_ref().is_err_and(is_recording_client_disconnect) {
                            break;
                        }
                        result?;
                    }
                    continue;
                }
            };
            let Some(frame) = frame else { break };
            if matches!(frame, Ok(Message::Close(_))) {
                break;
            }
            // The client can close with requests or notifications pending during shutdown.
            if frame.as_ref().is_err_and(is_recording_client_disconnect) {
                break;
            }
            let Message::Text(text) = frame? else {
                continue;
            };
            let message = serde_json::from_str::<JSONRPCMessage>(&text)?;
            match message {
                JSONRPCMessage::Request(request) if request.method == "initialize" => {
                    let result = websocket
                        .send(Message::Text(
                            serde_json::to_string(&JSONRPCMessage::Response(JSONRPCResponse {
                                id: request.id,
                                result: serde_json::json!({
                                    "userAgent": "codex-tui-test",
                                    "codexHome": codex_home,
                                }),
                            }))?
                            .into(),
                        ))
                        .await;
                    if result.as_ref().is_err_and(is_recording_client_disconnect) {
                        break;
                    }
                    result?;
                }
                JSONRPCMessage::Request(request) => {
                    request_sink
                        .lock()
                        .expect("request recorder lock")
                        .push(request.clone());
                    if realtime_behavior == RealtimeRequestBehavior::AcceptSpeechAndStallStop
                        && request.method == "thread/realtime/stop"
                    {
                        continue;
                    }
                    let request_id = request.id.clone();
                    let params = request.params.as_ref();
                    if request.method == "thread/loaded/list" {
                        reject_overview_read =
                            history_capabilities == HistoryCapabilities::FirstOverviewReadFails;
                    }
                    let legacy_history = matches!(
                        history_capabilities,
                        HistoryCapabilities::LegacyOnly
                            | HistoryCapabilities::LegacyOnlyUnsupportedVariant
                            | HistoryCapabilities::LegacyDynamicToolsAndHistory
                    );
                    let requires_pagination = match request.method.as_str() {
                        "thread/start" => params
                            .and_then(|params| params.get("historyMode"))
                            .is_some_and(|mode| !mode.is_null()),
                        "thread/resume" | "thread/fork" => params
                            .and_then(|params| params.get("excludeTurns"))
                            .and_then(serde_json::Value::as_bool)
                            .unwrap_or(false),
                        "thread/turns/list" | "thread/items/list" => true,
                        _ => false,
                    };
                    let reject_fork_hydration = history_capabilities
                        == HistoryCapabilities::ForkHydrationFails
                        && request.method == "thread/items/list"
                        && request_sink
                            .lock()
                            .expect("request recorder lock")
                            .iter()
                            .any(|recorded| recorded.method == "thread/fork");
                    let reject_dynamic_tools = history_capabilities
                        == HistoryCapabilities::LegacyDynamicToolsAndHistory
                        && request.method == "thread/start"
                        && params
                            .and_then(|params| params.get("dynamicTools"))
                            .and_then(serde_json::Value::as_array)
                            .is_some_and(|tools| {
                                tools.iter().any(|tool| tool["type"] == "namespace")
                            });
                    let fake_realtime_response = (realtime_behavior
                        == RealtimeRequestBehavior::AcceptStart
                        && request.method == "thread/realtime/start")
                        || (matches!(
                            realtime_behavior,
                            RealtimeRequestBehavior::AcceptSpeech
                                | RealtimeRequestBehavior::AcceptSpeechAndStallStop
                        ) && request.method == "thread/realtime/appendSpeech");
                    let response = if fake_realtime_response {
                        JSONRPCMessage::Response(JSONRPCResponse {
                            id: request_id,
                            result: serde_json::json!({}),
                        })
                    } else if (matches!(
                        history_capabilities,
                        HistoryCapabilities::ItemsListFails
                            | HistoryCapabilities::ItemsAndSummaryTurnsFail
                    ) && (request.method == "thread/items/list"
                        || (history_capabilities == HistoryCapabilities::ItemsAndSummaryTurnsFail
                            && request.method == "thread/turns/list"
                            && params.is_some_and(|params| params["itemsView"] == "summary"))))
                        || (request.method == "thread/read"
                            && std::mem::take(&mut reject_overview_read))
                        || (history_capabilities == HistoryCapabilities::ReadAfterResumeFails
                            && request.method == "thread/read"
                            && request_sink
                                .lock()
                                .expect("request recorder lock")
                                .iter()
                                .any(|recorded| recorded.method == "thread/resume"))
                    {
                        JSONRPCMessage::Error(JSONRPCError {
                            id: request_id,
                            error: JSONRPCErrorError {
                                code: -32603,
                                data: None,
                                message: "saved history unavailable".to_string(),
                            },
                        })
                    } else if matches!(
                        history_capabilities,
                        HistoryCapabilities::LegacyRateLimits
                            | HistoryCapabilities::LegacyRateLimitsIgnoresThreadId
                    ) && request.method == "account/rateLimits/read"
                    {
                        if history_capabilities == HistoryCapabilities::LegacyRateLimits
                            && params.is_some_and(serde_json::Value::is_object)
                        {
                            JSONRPCMessage::Error(JSONRPCError {
                                id: request_id,
                                error: JSONRPCErrorError {
                                    code: -32600,
                                    message: "Invalid request: invalid type: map, expected unit"
                                        .into(),
                                    data: None,
                                },
                            })
                        } else {
                            // Older ChatGPT responses can omit accountId and still include USD spend.
                            let unit =
                                if history_capabilities == HistoryCapabilities::LegacyRateLimits {
                                    "credit"
                                } else {
                                    "usd"
                                };
                            let snapshot = serde_json::from_value(serde_json::json!({
                                "limitId": "codex", "planType": "business",
                                "individualLimit": {
                                    "unit": unit, "used": "32", "limit": "100",
                                    "remainingPercent": 68, "resetsAt": 2000000000
                                }
                            }))?;
                            JSONRPCMessage::Response(JSONRPCResponse {
                                id: request_id,
                                result: serde_json::to_value(
                                    super::rate_limits::account_rate_limits_response(snapshot),
                                )?,
                            })
                        }
                    } else if let HistoryCapabilities::ConfigReadUnsupported(code) =
                        history_capabilities
                        && request.method == "config/read"
                    {
                        JSONRPCMessage::Error(JSONRPCError {
                            id: request_id,
                            error: JSONRPCErrorError {
                                code,
                                data: None,
                                message: "unknown variant `config/read`".to_string(),
                            },
                        })
                    } else if matches!(
                        (history_capabilities, request.method.as_str()),
                        (HistoryCapabilities::ConfigReadFails, "config/read")
                            | (
                                HistoryCapabilities::ConfigRequirementsReadFails,
                                "configRequirements/read"
                            )
                    ) {
                        JSONRPCMessage::Error(JSONRPCError {
                            id: request_id,
                            error: JSONRPCErrorError {
                                code: -32603,
                                data: None,
                                message: "config temporarily unavailable".to_string(),
                            },
                        })
                    } else if history_capabilities == HistoryCapabilities::SuperBindingsUnsupported
                        && request.method == "config/value/write"
                    {
                        JSONRPCMessage::Error(JSONRPCError {
                            id: request_id,
                            error: JSONRPCErrorError {
                                code: -32600,
                                data: None,
                                message: "Invalid configuration: unknown key `super-left`"
                                    .to_string(),
                            },
                        })
                    } else if matches!(
                        history_capabilities,
                        HistoryCapabilities::ThreadStartFails
                            | HistoryCapabilities::ThreadStartWhileShuttingDown
                            | HistoryCapabilities::ThreadStartDuringLegacyShutdown
                    ) && request.method == "thread/start"
                    {
                        let (code, message, data) = match history_capabilities {
                            HistoryCapabilities::ThreadStartWhileShuttingDown => (
                                -32600,
                                "not accepting new actions",
                                Some(serde_json::json!({ "reason": "serverShuttingDown" })),
                            ),
                            HistoryCapabilities::ThreadStartDuringLegacyShutdown => {
                                (-32600, "Server is draining; retry after reconnecting", None)
                            }
                            _ => (-32603, "replacement unavailable", None),
                        };
                        JSONRPCMessage::Error(JSONRPCError {
                            id: request_id,
                            error: JSONRPCErrorError {
                                code,
                                data,
                                message: message.to_string(),
                            },
                        })
                    } else if request.method == "thread/list"
                        && params.is_some_and(|params| params["sortKey"] == "recency_at")
                        && std::mem::take(&mut reject_thread_list)
                    {
                        JSONRPCMessage::Error(JSONRPCError {
                            id: request_id,
                            error: JSONRPCErrorError {
                                code: -32603,
                                data: None,
                                message: "thread listing unavailable".to_string(),
                            },
                        })
                    } else if history_capabilities == HistoryCapabilities::LegacyOnly
                        && request.method == "thread/list"
                        && params.is_some_and(|params| params["sortKey"] == "recency_at")
                    {
                        JSONRPCMessage::Error(JSONRPCError {
                            id: request_id,
                            error: JSONRPCErrorError {
                                code: -32602,
                                data: None,
                                message: "unknown variant `recency_at`".to_string(),
                            },
                        })
                    } else if reject_dynamic_tools {
                        JSONRPCMessage::Error(JSONRPCError {
                            id: request_id,
                            error: JSONRPCErrorError {
                                code: -32602,
                                data: None,
                                message: "missing field `inputSchema`".to_string(),
                            },
                        })
                    } else if (legacy_history && requires_pagination)
                        || (history_capabilities == HistoryCapabilities::FirstTurnPageUnsupported
                            && request.method == "thread/turns/list")
                    {
                        let (code, message) = if history_capabilities
                            == HistoryCapabilities::LegacyOnlyUnsupportedVariant
                            && request.method == "thread/start"
                        {
                            (-32602, "unknown variant \"paginated\", expected \"legacy\"")
                        } else {
                            (-32601, "method not found")
                        };
                        JSONRPCMessage::Error(JSONRPCError {
                            id: request_id,
                            error: JSONRPCErrorError {
                                code,
                                data: None,
                                message: message.to_string(),
                            },
                        })
                    } else if reject_fork_hydration {
                        JSONRPCMessage::Error(JSONRPCError {
                            id: request_id,
                            error: JSONRPCErrorError {
                                code: -32603,
                                data: None,
                                message: "fork history hydration failed".to_string(),
                            },
                        })
                    } else {
                        let background = request.method == "thread/backgroundTerminals/list" && {
                            inventories += usize::from(inventories > 0);
                            matches!(inventories, 2 | 4)
                        };
                        let detach = request.method == "thread/unsubscribe";
                        let mut request = serde_json::from_value::<ClientRequest>(
                            serde_json::to_value(request)?,
                        )?;
                        // Simulate an older store while advertising pagination for the first probe.
                        if (legacy_history
                            || history_capabilities
                                == HistoryCapabilities::FirstTurnPageUnsupported)
                            && let ClientRequest::ThreadStart { params, .. } = &mut request
                        {
                            params.history_mode = Some(ThreadHistoryMode::Legacy);
                        }
                        let advertise_paginated = history_capabilities
                            == HistoryCapabilities::FirstTurnPageUnsupported
                            && matches!(&request, ClientRequest::ThreadRead { params, .. } if !params.include_turns);
                        if let ClientRequest::ThreadList { params, .. } = &request
                            && let Some((root, started, release)) = blocked_thread_list.take()
                        {
                            assert_eq!(params.ancestor_thread_id, Some(root.to_string()));
                            assert_eq!(params.sort_direction, Some(SortDirection::Desc));
                            let _ = started.send(());
                            let _ = release.await;
                        }
                        let force_failure = matches!(
                            &request,
                            ClientRequest::ThreadSetName { params, .. }
                                if failed_thread_name == Some(params.name.as_str())
                        ) || matches!(
                            &request,
                            ClientRequest::ThreadFork { params, .. }
                                if params.cwd.as_deref().is_some_and(|cwd| cwd.ends_with("failure"))
                                    && { reject_detach = true; true }
                        ) || (detach && std::mem::take(&mut reject_detach));
                        if force_failure {
                            JSONRPCMessage::Error(JSONRPCError {
                                id: request_id,
                                error: JSONRPCErrorError {
                                    code: -32603,
                                    message: "forced thread/name/set failure".to_string(),
                                    data: None,
                                },
                            })
                        } else {
                            let returning_thread = matches!(
                                &request,
                                ClientRequest::ThreadStart { .. }
                                    | ClientRequest::ThreadResume { .. }
                                    | ClientRequest::ThreadFork { .. }
                            ) || matches!(&request, ClientRequest::ThreadRead { params, .. } if params.include_turns);
                            let mut result = embedded.request(request).await?;
                            if history_capabilities == HistoryCapabilities::MissingDaybreakMetadata
                                && let Ok(value) = &mut result
                                && let Some(thread) = value
                                    .get_mut("thread")
                                    .and_then(serde_json::Value::as_object_mut)
                            {
                                thread.remove("daybreakEnabled");
                                thread.remove("daybreakProgramPropagationEnrolled");
                            }
                            if returning_thread
                                && let HistoryCapabilities::MismatchedThreadId(id) =
                                    history_capabilities
                                && let Ok(value) = &mut result
                            {
                                value["thread"]["id"] = serde_json::json!(id);
                            }
                            if advertise_paginated && let Ok(value) = &mut result {
                                value["thread"]["historyMode"] = serde_json::json!("paginated");
                            }
                            if background {
                                let terminal = r#"{"data":[{"itemId":"x","processId":"42","command":"sleep 60","cwd":"/"}],"nextCursor":null}"#;
                                result = Ok(serde_json::from_str(terminal)?);
                            }
                            match result {
                                Ok(result) => JSONRPCMessage::Response(JSONRPCResponse {
                                    id: request_id,
                                    result,
                                }),
                                Err(error) => JSONRPCMessage::Error(JSONRPCError {
                                    id: request_id,
                                    error,
                                }),
                            }
                        }
                    };
                    let result = websocket
                        .send(Message::Text(serde_json::to_string(&response)?.into()))
                        .await;
                    if result.as_ref().is_err_and(is_recording_client_disconnect) {
                        break;
                    }
                    result?;
                }
                JSONRPCMessage::Notification(notification)
                    if notification.method == "initialized" => {}
                JSONRPCMessage::Notification(notification) => {
                    embedded
                        .notify(serde_json::from_value::<ClientNotification>(
                            serde_json::to_value(notification)?,
                        )?)
                        .await?;
                }
                JSONRPCMessage::Response(response) => {
                    request_sink
                        .lock()
                        .expect("request recorder lock")
                        .push(JSONRPCRequest {
                            id: response.id,
                            method: "server/request/response".to_string(),
                            params: Some(response.result),
                            trace: None,
                        });
                }
                JSONRPCMessage::Error(error) => {
                    request_sink
                        .lock()
                        .expect("request recorder lock")
                        .push(JSONRPCRequest {
                            id: error.id,
                            method: "server/request/error".to_string(),
                            params: Some(serde_json::to_value(error.error)?),
                            trace: None,
                        });
                }
            }
        }
        embedded.shutdown().await?;
        Ok(())
    });
    let app_server = crate::connect_remote_app_server(crate::RemoteAppServerEndpoint::WebSocket {
        websocket_url,
        auth_token: None,
    })
    .await?;

    Ok((
        AppServerSession::new(
            crate::backend_id::BackendId::new(),
            app_server,
            thread_params_mode,
        )
        .with_local_codex_home(&config.codex_home),
        requests,
        proxy,
    ))
}

fn create_history_rollout(
    config: &Config,
    history_mode: ThreadHistoryMode,
    preview: &str,
) -> Result<ThreadId> {
    let create_rollout = match history_mode {
        ThreadHistoryMode::Legacy => create_fake_rollout,
        ThreadHistoryMode::Paginated => create_fake_paginated_rollout,
    };
    let thread_id = create_rollout(
        config.codex_home.as_path(),
        "2026-01-02T00-00-00",
        "2026-01-02T00:00:00Z",
        preview,
        Some(config.model_provider_id.as_str()),
        /*git_info*/ None,
    )
    .map_err(|err| color_eyre::eyre::eyre!("failed to create history rollout: {err}"))?;
    Ok(ThreadId::from_string(&thread_id)?)
}

pub(super) fn recorded_params(requests: &RecordedRequests, method: &str) -> Vec<serde_json::Value> {
    requests
        .lock()
        .expect("request recorder lock")
        .iter()
        .filter(|request| request.method == method)
        .map(|request| request.params.clone().unwrap_or(serde_json::Value::Null))
        .collect()
}

async fn make_history_test_app() -> Result<(Box<App>, tempfile::TempDir)> {
    let mut app = make_test_app().await;
    let codex_home = tempdir()?;
    app.config.codex_home = codex_home.path().to_path_buf().abs();
    app.config.sqlite = SqliteConfig::new_for_testing(codex_home.path().abs());
    Ok((app, codex_home))
}

#[tokio::test]
async fn fork_keeps_a_collapsed_question_draft_in_the_source_chat() -> Result<()> {
    let (mut app, _home) = make_history_test_app().await?;
    let source = create_history_rollout(&app.config, ThreadHistoryMode::Legacy, "original")?;
    let mut server = crate::start_embedded_app_server_for_picker(&app.config).await?;
    app.bind_test_backend(server.backend_id());
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let session = test_thread_session(source, app.config.cwd.to_path_buf());
    app.enqueue_primary_thread_session(session, vec![]).await?;
    let question = serde_json::from_value(serde_json::json!({
        "type": "agentMessage", "id": "question", "text": "Where?",
        "questions": [{"title": "Which region?"}]
    }))?;
    app.enqueue_thread_notification(source, turn_started_notification(source, "turn"))
        .await?;
    app.enqueue_thread_notification(source, completed_item(source, "turn", question))
        .await?;
    app.drain_active_thread_events(&mut tui).await?;
    let expand = KeyEvent::new(KeyCode::Up, KeyModifiers::ALT);
    app.chat_widget.handle_key_event(expand);
    app.chat_widget.handle_paste("Northern Europe".into());
    app.chat_widget
        .handle_key_event(KeyEvent::new(KeyCode::Down, KeyModifiers::ALT));
    assert!(app.chat_widget.composer_is_empty());

    Box::pin(app.handle_event(
        &mut tui,
        &mut server,
        AppEvent::ForkCurrentSession { name: None },
    ))
    .await?;
    assert_ne!(app.chat_widget.thread_id(), Some(source));
    assert!(!app.chat_widget.needs_question_answer_history());
    Box::pin(app.select_agents_overview_thread(&mut tui, &mut server, source)).await?;
    app.chat_widget.handle_key_event(expand);
    let popup = render_bottom_popup(&app.chat_widget, /*width*/ 80);
    assert_eq!(popup.matches("Northern Europe").count(), 1, "{popup}");
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn oss_daemon_resume_rejects_a_loaded_thread_using_another_provider() -> Result<()> {
    use crate::app_server_session::ResumeModelSettings;

    let (app, _home) = make_history_test_app().await?;
    let (mut server, requests, proxy) = start_recording_app_server(
        &app.config,
        /*blocked_thread_list*/ None,
        /*failed_thread_name*/ None,
    )
    .await?;
    let id = create_history_rollout(&app.config, ThreadHistoryMode::Legacy, "saved thread")?;
    let loaded = server
        .resume_thread(
            &app.local_settings,
            app.config.clone(),
            id,
            ResumeModelSettings::RestoreFromThread,
        )
        .await?;
    assert_eq!(loaded.session.model_provider_id, "openai");

    // Keep the first subscription alive while an OSS launch requests a different provider.
    let mut oss = server.request_view();
    oss.model_provider_override = Some("ollama".into());
    let error = oss
        .resume_thread_with_permission_overrides(
            &app.local_settings,
            app.config.clone(),
            id,
            ResumeModelSettings::Launch {
                model: Some("local-model".into()),
                effort: None,
            },
            crate::resume_permissions::ResumePermissions::PRESET,
        )
        .await
        .expect_err("the OSS launch must reject the loaded OpenAI thread");
    let message = error.to_string();
    assert!(
        message.contains("ollama") && message.contains("openai"),
        "{message}"
    );
    assert!(recorded_params(&requests, "thread/settings/update").is_empty());
    assert!(recorded_params(&requests, "turn/start").is_empty());

    // Resuming without a launch override still restores the existing thread.
    let restored = oss
        .resume_thread(
            &app.local_settings,
            app.config.clone(),
            id,
            ResumeModelSettings::RestoreFromThread,
        )
        .await?;
    assert_eq!(restored.session.model_provider_id, "openai");
    drop(oss);
    server.shutdown().await?;
    proxy.await??;
    Ok(())
}

#[tokio::test]
async fn approve_for_me_updates_only_the_initially_resumed_thread() -> Result<()> {
    use crate::resume_permissions::ResumePermissions;

    let (mut app, _home) = make_history_test_app().await?;
    let home = app.config.codex_home.clone();
    let cwd = app.config.cwd.clone();
    let requirements = home.join("requirements.toml");
    let loader = LoaderOverrides {
        system_requirements_path: Some(requirements.to_path_buf()),
        ..LoaderOverrides::without_managed_config_for_tests()
    };
    let extra = home.join("extra");
    std::fs::create_dir_all(extra.join(".git"))?;
    app_test_support::MockResponsesConfig::new("http://127.0.0.1:9")
        .with_root_config("project_doc_max_bytes = 0")
        .with_extra_config(&format!(
            "[windows]\nsandbox = 'elevated'\n[sandbox_workspace_write]\nwritable_roots = ['{}']",
            extra.display()
        ))
        .write(&home)?;
    app.config = app.rebuild_config_for_cwd(cwd.to_path_buf()).await?;
    let mut server = crate::start_embedded_app_server_for_picker(&app.config).await?;
    let first = create_history_rollout(&app.config, ThreadHistoryMode::Legacy, "first")?;
    let local = app.local_settings.clone();
    let model = app.resume_model_settings(&app.config);
    let loaded = server
        .resume_thread(&local, app.config.clone(), first, model.clone())
        .await?;
    let permissions = |s: &ThreadSessionState| {
        (
            s.approval_policy,
            s.approvals_reviewer,
            s.permission_profile
                .legacy_sandbox_policy_label(cwd.as_path()),
        )
    };
    let defaults = permissions(&loaded.session);

    let mut preset = codex_utils_cli::CliConfigOverrides::default();
    codex_utils_cli::SharedCliOptions {
        auto_review: true,
        ..Default::default()
    }
    .take_auto_review_config_overrides(&mut preset);
    let builder = crate::legacy_core::config::ConfigBuilder::default()
        .codex_home(home.to_path_buf())
        .fallback_cwd(Some(cwd.to_path_buf()))
        .loader_overrides(loader.clone())
        .cli_overrides(preset.parse_overrides().unwrap());
    let overrides = ResumePermissions::PRESET;
    let resume = async |server: &mut AppServerSession, config| {
        server
            .resume_thread_with_permission_overrides(
                &local,
                config,
                first,
                model.clone(),
                overrides,
            )
            .await
    };

    // Loaded threads need a settings update, not just resume overrides.
    let scoped = builder.clone().build().await?;
    let other_workspace = builder
        .clone()
        .harness_overrides(crate::legacy_core::config::ConfigOverrides {
            default_permissions: Some(":workspace".into()),
            additional_writable_roots: vec![extra.to_path_buf(), home.to_path_buf()],
            ..Default::default()
        })
        .build()
        .await?;
    assert!(resume(&mut server, other_workspace).await.is_err());
    server.thread_settings_update_supported = false;
    assert!(resume(&mut server, scoped.clone()).await.is_err());
    server.thread_settings_update_supported = true;
    let resumed = resume(&mut server, scoped).await?;
    assert_eq!(
        permissions(&resumed.session),
        (
            AskForApproval::OnRequest,
            ApprovalsReviewer::AutoReview,
            "workspace-write"
        )
    );
    app.enqueue_primary_thread_session(resumed.session, resumed.turns)
        .await?;

    // Neither restriction is visible in the loaded thread's sandbox summary.
    for rule in [
        "[permissions.network]\ndenied_domains = ['blocked.test']",
        "[permissions.filesystem]\ndeny_read = ['private']",
    ] {
        std::fs::write(&requirements, rule)?;
        let restricted = builder.clone().build().await?;
        assert!(resume(&mut server, restricted).await.is_err(), "{rule}");
    }

    let mut tui = crate::tui::test_support::make_test_tui()?;
    app.start_fresh_session(
        &mut tui,
        &mut server,
        FreshSessionStart::PreserveCurrentView(None),
        /*initial_user_message*/ None,
        /*new_thread_name*/ None,
    )
    .await;
    let fresh = app.root_session().await.unwrap();
    assert_eq!(permissions(&fresh), defaults);
    let other = create_history_rollout(&app.config, ThreadHistoryMode::Legacy, "other")?;
    let other = server
        .resume_thread(&local, app.config.clone(), other, model.clone())
        .await?;
    assert_eq!(permissions(&other.session), defaults);
    server.shutdown().await?;

    // A cold load applies the read denial. Inspect the live policy, not the wire summary.
    #[cfg(unix)]
    {
        let mut server = Box::pin(crate::start_app_server_for_picker(
            crate::backend_id::BackendId::new(),
            &app.config,
            &crate::AppServerTarget::Embedded,
            Vec::new(),
            loader,
            Arc::new(EnvironmentManager::default_for_tests()),
        ))
        .await?;
        resume(&mut server, builder.build().await?).await?;
        let live = server.live_thread_permissions(first).await?.unwrap();
        let policy = live.profile.file_system_sandbox_policy();
        assert!(!policy.can_read_local_path_with_cwd(&home.join("private"), cwd.as_path()));
        assert!(policy.can_read_local_path_with_cwd(&home.join("public"), cwd.as_path()));
        server.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn first_prompt_counts_once_before_and_after_resume() -> Result<()> {
    use crate::app::session_lifecycle::ThreadAttachPresentation::Fresh;
    use crate::app::session_lifecycle::ThreadAttachPresentation::SessionLineage;
    use core_test_support::responses;

    let (mut app, mut events, _ops) = make_test_app_with_channels().await;
    let model = responses::start_mock_server().await;
    app_test_support::MockResponsesConfig::new(&model.uri()).write(&app.config.codex_home)?;
    app.config = app
        .rebuild_config_for_cwd(app.config.cwd.to_path_buf())
        .await?;
    let metrics = Collector::new();
    app.statusline_metrics = metrics.metrics();
    let mut server = crate::start_embedded_app_server_for_picker(&app.config).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let saved = create_history_rollout(&app.config, ThreadHistoryMode::Legacy, "saved prompt")?;
    let fresh = server.start_thread(&app.config).await?;
    let resumed = server
        .resume_thread(
            &app.local_settings,
            app.config.clone(),
            saved,
            app.resume_model_settings(&app.config),
        )
        .await?;

    for (thread, presentation, mode) in [
        (fresh, Fresh, "feature_off"),
        (resumed, SessionLineage, "builtin"),
    ] {
        let thread_id = thread.session.thread_id;
        app.replace_chat_widget_with_app_server_thread(
            &mut tui,
            thread,
            presentation,
            /*initial_user_message*/ None,
        )
        .await?;
        drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
        app.chat_widget.statusline_feature_enabled = mode == "builtin";
        for text in ["first prompt", "follow-up"] {
            let sent = responses::mount_sse_once(&model, responses::sse_completed("ok")).await;
            app.chat_widget.apply_external_edit(text.into());
            app.chat_widget.handle_key_event(KeyCode::Enter.into());
            drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
            super::safety_buffering::wait_for_turn_completed(&mut app, &mut server, thread_id)
                .await;
            let input = sent.single_request().message_input_texts("user");
            assert_eq!(input.last().map(String::as_str), Some(text));
        }
        assert_eq!(metrics.snapshot(), [format!("first_prompt mode={mode} 1")]);
    }
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn read_only_history_hides_the_statusline_until_interactive_resume() -> Result<()> {
    let (mut app, _codex_home) = make_history_test_app().await?;
    let thread_id = create_history_rollout(&app.config, ThreadHistoryMode::Legacy, "saved prompt")?;
    app.config
        .permissions
        .set_permission_profile(PermissionProfile::read_only())?;
    let mut server = crate::start_embedded_app_server_for_picker(&app.config).await?;
    app.chat_widget.setup_status_line(
        vec![crate::bottom_pane::StatusLineItem::SessionId],
        /*use_theme_colors*/ false,
    );

    app.enqueue_primary_thread_session(
        test_thread_session(thread_id, app.config.cwd.to_path_buf()),
        Vec::new(),
    )
    .await?;
    assert!(render_bottom_popup(&app.chat_widget, /*width*/ 100).contains(&thread_id.to_string()));

    let (view, _) = server
        .read_thread_for_viewing(&app.config, &app.local_settings, thread_id)
        .await?;
    app.enqueue_primary_thread_session(view.session, view.turns)
        .await?;
    assert!(app.chat_widget.statusline_state().is_none());
    assert!(app.terminal_resume_candidate().await.is_none());
    let footer = render_bottom_popup(&app.chat_widget, /*width*/ 100);
    insta::assert_snapshot!(footer, @r"
    › Ask Codex to do anything

      ? for shortcuts
    ");

    for window in [Some(100_000), None] {
        app.chat_widget.handle_server_notification(
            token_usage_notification(thread_id, "turn-1", window),
            /*replay_kind*/ None,
        );
        assert_eq!(render_bottom_popup(&app.chat_widget, /*width*/ 100), footer);
    }

    let live = server
        .resume_thread(
            &app.local_settings,
            app.config.clone(),
            thread_id,
            app.resume_model_settings(&app.config),
        )
        .await?;
    assert_eq!(
        live.session.permission_profile,
        PermissionProfile::read_only()
    );
    app.enqueue_primary_thread_session(live.session, live.turns)
        .await?;
    assert!(app.chat_widget.statusline_state().is_some());
    assert_eq!(
        app.terminal_resume_candidate().await.unwrap().0.thread_id,
        thread_id
    );
    let footer = render_bottom_popup(&app.chat_widget, /*width*/ 100);
    assert!(footer.contains(&thread_id.to_string()), "{footer}");
    app.chat_widget
        .setup_status_line(Vec::new(), /*use_theme_colors*/ false);
    app.chat_widget.handle_server_notification(
        token_usage_notification(thread_id, "turn-2", /*model_context_window*/ None),
        /*replay_kind*/ None,
    );
    assert!(render_bottom_popup(&app.chat_widget, /*width*/ 100).contains("10 used"));
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn cloud_resume_with_current_directory_needs_no_cwd_override() -> Result<()> {
    use codex_config::types::ResumeCwdMode;

    let (mut app, codex_home) = make_history_test_app().await?;
    std::fs::write(
        &app.local_settings.user_config_path,
        "[tui]\nresume_cwd = 'current'\n",
    )?;
    app.launch_cwd = codex_home.path().to_path_buf();
    let mut backend_settings = app.backend_settings();
    backend_settings.target = AppServerTarget::Cloud;
    let (client, _commands, _events) =
        codex_app_server_client::CloudClient::channel(/*capacity*/ 1);
    let mut server = AppServerSession::new(
        crate::backend_id::BackendId::new(),
        codex_app_server_client::AppServerClient::Cloud(client),
        crate::app_server_session::ThreadParamsMode::Cloud,
    );
    let session = SessionTarget {
        backend_id: server.backend_id(),
        path: None,
        thread_id: ThreadId::new(),
        cwd: Some(test_path_buf("/workspace")),
        history_mode: None,
    };
    let mut tui = crate::tui::test_support::make_test_tui()?;

    let (config, local_settings) = Box::pin(app.resume_config_for_target(
        &mut tui,
        &mut server,
        &session,
        super::super::resume_preparation::ResumeSource::Backend(&backend_settings),
    ))
    .await
    .map_err(|_| color_eyre::eyre::eyre!("Cloud resume should allow its own workspace"))?;
    assert_eq!(
        (config.cwd, local_settings.tui.resume_cwd),
        (app.config.cwd.clone(), Some(ResumeCwdMode::Current))
    );
    Ok(())
}

#[tokio::test]
async fn in_app_resume_picker_uses_the_host_directory_from_local_and_cloud() -> Result<()> {
    use crate::app::agents_overview::tests::overview_session_stub;
    use crate::app::backend_sessions::BackendSessions;
    use crate::backend_id::BackendId;
    use codex_app_server_client::CloudOperation;
    use codex_app_server_protocol::ThreadListCwdFilter;

    for (target, local_connected) in [
        (AppServerTarget::Embedded, true),
        (AppServerTarget::Cloud, true),
        (AppServerTarget::Embedded, false),
    ] {
        let (mut app, _events, _) = make_test_app_with_channels().await;
        let host = app.config.cwd.to_path_buf();
        let local_id = BackendId::new();
        let cloud_id = BackendId::new();
        let (local, mut local_requests, local_events) =
            overview_session_stub(local_id, crate::ThreadParamsMode::Embedded);
        let (cloud, mut cloud_requests, _cloud_events) =
            overview_session_stub(cloud_id, crate::ThreadParamsMode::Cloud);
        let mut backends = BackendSessions::from_initial(cloud, vec![local]);
        if target == AppServerTarget::Cloud {
            app.config.cwd = host.join("cloud-executor").abs();
            app.bind_test_backend(cloud_id);
        } else {
            app.bind_test_backend(local_id);
        }
        app.app_server_target = target;
        if !local_connected {
            drop(local_events);
            let (owner, event) = backends.next_event(local_id, /*paused_backend*/ None).await;
            assert_eq!(owner, local_id);
            assert!(event.is_none());
        }
        let mut tui = crate::tui::test_support::make_test_tui()?;
        tui.set_alt_screen_enabled(/*enabled*/ false);
        tui.pause_events();
        let request = tokio::time::timeout(std::time::Duration::from_secs(/*secs*/ 5), async {
            tokio::select! {
                result = app.open_resume_picker_for_backends(&mut tui, &mut backends) =>
                    panic!("picker exited before listing sessions: {result:?}"),
                command = cloud_requests.recv() => {
                    assert!(!local_connected, "Cwd should only query Local");
                    command.expect("Cloud listing")
                }
                command = local_requests.recv() => {
                    assert!(local_connected, "Local is disconnected");
                    command.expect("Local listing")
                }
            }
        })
        .await?;
        let CloudOperation::Request(request) = request.operation else {
            panic!("expected a request");
        };
        let ClientRequest::ThreadList { params, .. } = request.as_ref() else {
            panic!("expected thread/list");
        };
        assert_eq!(
            params.cwd,
            local_connected.then(|| ThreadListCwdFilter::One(host.display().to_string()))
        );
    }
    Ok(())
}

#[tokio::test]
async fn in_app_remote_resume_picker_lists_all_providers_after_provider_switch() -> Result<()> {
    let (mut app, _codex_home) = make_history_test_app().await?;
    let remote_root = tempdir()?;
    let remote_cwd = remote_root.path().join("project");
    std::fs::create_dir(&remote_cwd)?;
    let (app_server, requests, proxy) = start_recording_remote_app_server(&app.config).await?;
    let mut app_server = app_server.with_remote_cwd_override(Some(remote_cwd.clone()));
    // Provider A's conversations must remain visible after switching to provider B.
    app_server.model_provider_override = Some("provider-b".to_string());
    app.bind_test_backend(app_server.backend_id());
    let mut backends = crate::app::backend_sessions::BackendSessions::new(app_server);

    let mut tui = crate::tui::test_support::make_test_tui()?;
    tui.set_alt_screen_enabled(/*enabled*/ false);
    tui.pause_events();
    let mut picker = Box::pin(app.open_resume_picker_for_backends(&mut tui, &mut backends));
    let params = tokio::time::timeout(std::time::Duration::from_secs(/*secs*/ 5), async {
        loop {
            if let Some(params) = recorded_params(&requests, "thread/list").pop() {
                break Ok::<_, color_eyre::Report>(params);
            }
            tokio::select! {
                result = &mut picker => {
                    result?;
                    break Err(color_eyre::eyre::eyre!(
                        "picker exited before requesting its thread list"
                    ));
                }
                _ = tokio::task::yield_now() => {}
            }
        }
    })
    .await??;
    drop(picker);
    backends.shutdown().await?;
    proxy.await??;

    assert_eq!(
        params["cwd"],
        serde_json::Value::String(remote_cwd.display().to_string())
    );
    assert_eq!(params["modelProviders"], serde_json::json!([]));
    Ok(())
}

#[tokio::test]
async fn delete_current_thread_navigates_only_after_success() -> Result<()> {
    let endpoint = crate::resolve_remote_addr("ws://127.0.0.1:4500")?;
    for target in [
        AppServerTarget::Embedded,
        AppServerTarget::LocalDaemon {
            allow_embedded_fallback: true,
            endpoint: endpoint.clone(),
        },
        AppServerTarget::Remote { endpoint },
    ] {
        let (mut app, _codex_home) = make_history_test_app().await?;
        let thread_id =
            create_history_rollout(&app.config, ThreadHistoryMode::Legacy, "delete me")?;
        let (mut server, requests, proxy) = start_recording_app_server(
            &app.config,
            /*blocked_thread_list*/ None,
            /*failed_thread_name*/ None,
        )
        .await?;
        app.app_server_target = target;
        let mut tui = crate::tui::test_support::make_test_tui()?;
        let missing_id = ThreadId::new();
        app.bind_thread_view(Some(missing_id));
        app.chat_widget.insert_str("Retained on failure");
        assert_matches!(
            app.delete_current_thread(&mut tui, &mut server).await?,
            AppRunControl::Continue
        );
        assert_eq!(app.active_thread_id(), Some(missing_id));
        assert_eq!(
            app.chat_widget.composer_text_with_pending(),
            "Retained on failure"
        );
        assert!(!app.agents_overview_has_focus());

        let resumed = server
            .resume_thread(
                &app.local_settings,
                app.config.clone(),
                thread_id,
                crate::app_server_session::ResumeModelSettings::RestoreFromThread,
            )
            .await?;
        app.bind_thread_view(Some(thread_id));
        app.enqueue_primary_thread_session(resumed.session.clone(), resumed.turns)
            .await?;
        app.chat_widget.handle_thread_session(resumed.session);
        let mut side_config = app.config.clone();
        side_config.ephemeral = true;
        let side = server
            .fork_side_thread(
                &app.local_settings,
                side_config.clone(),
                /*parent_permissions*/ None,
                thread_id,
                /*selected_profile*/ None,
                crate::app_server_session::SideChatStorage::Temporary,
            )
            .await?;
        let side_id = side.session.thread_id;
        app.threads
            .side_threads
            .insert(side_id, SideThreadState::new(thread_id));
        let unrelated_side = ThreadId::new();
        app.threads
            .side_threads
            .insert(unrelated_side, SideThreadState::new(ThreadId::new()));
        // The recording proxy rejects the next unsubscribe after a failed fork.
        side_config.cwd = side_config.cwd.join("failure");
        assert!(
            server
                .fork_thread_for_directory_change(
                    &app.local_settings,
                    side_config,
                    thread_id,
                    /*selected_profile*/ None,
                )
                .await
                .is_err()
        );
        assert_matches!(
            app.delete_current_thread(&mut tui, &mut server).await?,
            AppRunControl::Continue
        );
        assert_eq!(app.active_thread_id(), Some(thread_id));
        assert!(app.threads.side_threads.contains_key(&side_id));
        assert!(!app.agents_overview_has_focus());
        assert_eq!(recorded_params(&requests, "thread/delete").len(), 1);
        let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
        app.app_event_tx = AppEventSender::new(tx);
        let control =
            Box::pin(app.handle_event(&mut tui, &mut server, AppEvent::DeleteCurrentThread))
                .await?;
        assert!(
            server
                .thread_read(thread_id, /*include_turns*/ false)
                .await
                .is_err()
        );
        assert_matches!(control, AppRunControl::Continue);
        assert_eq!(
            app.threads.side_threads.keys().copied().collect::<Vec<_>>(),
            vec![unrelated_side]
        );
        assert_eq!(
            recorded_params(&requests, "thread/unsubscribe"),
            vec![serde_json::json!({"threadId": side_id.to_string()}); 2]
        );
        loop {
            let event = tokio::time::timeout(Duration::from_secs(/*secs*/ 5), events.recv())
                .await?
                .expect("command center refresh");
            let refreshed = matches!(&event, AppEvent::AgentsOverviewThreadsLoaded { .. });
            Box::pin(app.handle_event(&mut tui, &mut server, event)).await?;
            if refreshed {
                break;
            }
        }
        assert_eq!(
            (
                app.active_thread_id(),
                app.root_thread_id(),
                app.chat_widget.thread_id()
            ),
            (None, None, None)
        );
        assert!(app.chat_widget.composer_is_empty());
        assert!(app.agents_overview_has_focus());
        assert_eq!(
            recorded_params(&requests, "thread/delete"),
            vec![
                serde_json::json!({"threadId": missing_id.to_string(), "savedSideChatIds": null}),
                serde_json::json!({"threadId": thread_id.to_string(), "savedSideChatIds": null}),
            ]
        );
        server.shutdown().await?;
        proxy.await??;
    }
    Ok(())
}

#[tokio::test]
async fn external_transport_registers_dynamic_tools_and_finds_task_mentions() -> Result<()> {
    let (app, _codex_home) = make_history_test_app().await?;
    let (mut app_server, requests, proxy) = Box::pin(start_recording_app_server(
        &app.config,
        /*blocked_thread_list*/ None,
        /*failed_thread_name*/ None,
    ))
    .await?;

    let started = app_server.start_thread(&app.config).await?;
    assert!(started.task_tools_available);
    assert!(app_server.task_tools_available(started.session.thread_id));
    let startup = crate::app_server_session::start_thread_with_request_handle(
        app_server.request_handle(),
        &app.local_settings,
        app.config.clone(),
        crate::app_server_session::ThreadParamsMode::Embedded,
        /*remote_cwd_override*/ None,
        app_server.thread_tool_transport(),
        crate::app_server_session::StartupLaunchChoices::default(),
    )
    .await?;
    assert!(startup.task_tools_available);

    let starts = recorded_params(&requests, "thread/start");
    assert_eq!(starts.len(), 2);
    for params in starts {
        assert_eq!(params["dynamicTools"][0]["type"], "namespace");
        assert_eq!(params["dynamicTools"][0]["name"], "codex_tui");
        assert_eq!(
            params["dynamicTools"][0]["tools"].as_array().map(Vec::len),
            Some(6)
        );
        assert!(
            params["dynamicTools"][0]["tools"]
                .as_array()
                .is_some_and(|tools| tools.iter().all(|tool| {
                    tool["deferLoading"] == true
                        && !crate::dynamic_tools::DELEGATION_TOOLS
                            .contains(&tool["name"].as_str().unwrap_or_default())
                }))
        );
    }
    let target_id = started.session.thread_id;
    app_server
        .thread_inject_items(target_id, vec![side_conversation_boundary()])
        .await?;
    codex_rollout::state_db::try_init(&app.config)
        .await
        .map_err(|err| color_eyre::eyre::eyre!("{err:#}"))?
        .set_thread_preview_if_empty(target_id, "Review database migration")
        .await
        .expect("seed searchable thread preview");
    app_server.shutdown().await?;
    proxy.await??;
    let (mut restarted_app_server, _restarted_requests, restarted_proxy) =
        Box::pin(start_recording_app_server(
            &app.config,
            /*blocked_thread_list*/ None,
            /*failed_thread_name*/ None,
        ))
        .await?;
    let resumed = Box::pin(restarted_app_server.resume_thread(
        &app.local_settings,
        app.config.clone(),
        target_id,
        crate::app_server_session::ResumeModelSettings::RestoreFromThread,
    ))
    .await?;
    assert!(resumed.task_tools_available);
    assert!(restarted_app_server.task_tools_available(target_id));
    let forked = Box::pin(restarted_app_server.fork_thread(
        &app.local_settings,
        app.config.clone(),
        target_id,
    ))
    .await?;
    assert!(forked.task_tools_available);
    assert!(restarted_app_server.task_tools_available(forked.session.thread_id));
    restarted_app_server
        .thread_set_name(target_id, "Bluebird".to_string())
        .await?;
    let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();

    let handle = restarted_app_server.request_handle();
    restarted_app_server.task_search.spawn(
        vec![handle],
        Arc::downgrade(&app.backend_registry.cloud_task_epoch),
        "bbd".to_string(),
        startup.session.thread_id,
        app.config.cwd.to_path_buf(),
        crate::app_event_sender::AppEventSender::new(sender),
    );

    let event = tokio::time::timeout(Duration::from_secs(/*secs*/ 5), events.recv())
        .await?
        .expect("expected task search results");
    let AppEvent::TaskSearchResult { matches, .. } = event else {
        panic!("expected task search results");
    };
    assert!(
        matches
            .iter()
            .any(|task| task.thread_id == target_id.to_string() && task.title == "Bluebird"),
        "expected created task in {matches:?}"
    );

    restarted_app_server.shutdown().await?;
    restarted_proxy.await??;
    Ok(())
}

#[tokio::test]
async fn embedded_archive_completes_after_opening_command_center() -> Result<()> {
    let (mut app, _codex_home) = make_history_test_app().await?;
    let thread_id = create_history_rollout(&app.config, ThreadHistoryMode::Legacy, "archive me")?;
    let mut server = crate::start_embedded_app_server_for_picker(&app.config).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let (_tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    app.bind_thread_view(Some(thread_id));
    Box::pin(app.archive_current_thread(&mut tui, &mut server)).await?;
    assert!(app.agents_overview_has_focus());
    assert_matches!(
        app.saved_openings.next_event(&mut events).await,
        Some(AppEvent::ArchiveFinished { thread_id: id, result: Ok(()), .. }) if id == thread_id
    );
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn archive_opens_command_center_before_the_server_replies() -> Result<()> {
    use crate::app::agents_overview::tests::overview_thread;
    use codex_app_server_client::AppServerClient;
    use codex_app_server_client::CloudClient;
    use codex_app_server_client::CloudOperation;
    use futures::FutureExt;

    for (mode, succeeded) in [
        (crate::ThreadParamsMode::Cloud, true),
        (crate::ThreadParamsMode::Remote, false),
    ] {
        let (mut app, old_events, _ops) = make_test_app_with_channels().await;
        let (client, mut commands, _server_events) = CloudClient::channel(/*capacity*/ 1);
        let mut server = AppServerSession::new(
            crate::backend_id::BackendId::new(),
            AppServerClient::Cloud(client),
            mode,
        );
        app.bind_test_backend(server.backend_id());
        app.app_server_target = if mode == crate::ThreadParamsMode::Cloud {
            AppServerTarget::Cloud
        } else {
            AppServerTarget::Remote {
                endpoint: crate::resolve_remote_addr("ws://127.0.0.1:4500")?,
            }
        };
        let thread_id = ThreadId::from_string("11111111-1111-4111-8111-111111111111")?;
        let other_id = ThreadId::new();
        for (id, name) in [(thread_id, "Archive me"), (other_id, "Keep me")] {
            app.threads.overview.threads.insert(
                id,
                Some(overview_thread(
                    id,
                    /*parent_thread_id*/ None,
                    name,
                    ThreadStatus::Idle,
                )),
            );
        }
        let session = test_thread_session(thread_id, app.config.cwd.to_path_buf());
        app.enqueue_primary_thread_session(session.clone(), Vec::new())
            .await?;
        app.chat_widget.handle_thread_session(session);
        app.ensure_thread_channel(other_id);
        app.chat_widget.insert_str("Unsent draft");
        let input = app.chat_widget.capture_thread_input_state().expect("draft");
        let tool_id = AppServerRequestId::Integer(123);
        let tool_key = (server.backend_id(), tool_id.clone());
        app.threads.dynamic_tool_tasks.insert(
            tool_key.clone(),
            dynamic_tool_tasks::DynamicToolTask {
                source: thread_id.to_string(),
                deferred: None,
                generation: uuid::Uuid::new_v4(),
                reply: server.request_handle().server_request_reply_handle(tool_id),
                task: Some(AbortOnDropHandle::new(tokio::spawn(std::future::pending()))),
            },
        );
        let mut tui = crate::tui::test_support::make_test_tui()?;

        assert_matches!(
            Box::pin(app.handle_event(&mut tui, &mut server, AppEvent::ArchiveCurrentThread))
                .now_or_never()
                .expect("the confirmation must not wait for the archive RPC")?,
            AppRunControl::Continue
        );
        assert!(app.agents_overview_has_focus());
        assert_eq!(app.current_displayed_thread_id(), None);
        assert_eq!(app.agents_overview.visible_thread_ids, [other_id]);
        assert_eq!(
            app.threads
                .input_states
                .get(&app.thread_view_key(thread_id)),
            Some(&input)
        );

        let command = commands
            .try_recv()
            .expect("archive queued ahead of refresh");
        assert!(matches!(
            command.operation,
            CloudOperation::Request(request)
                if matches!(request.as_ref(), ClientRequest::ThreadArchive { params, .. }
                    if params.thread_id == thread_id.to_string())
        ));
        let reply = if succeeded {
            Ok(serde_json::json!({}))
        } else {
            Err(JSONRPCErrorError {
                code: -32000,
                message: "Archive rejected".into(),
                data: None,
            })
        };
        // Reconnect replaces the UI event channel without losing archive results.
        let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
        app.app_event_tx = AppEventSender::new(tx);
        drop(old_events);
        command.response.send(Ok(reply)).expect("archive pending");
        let event = app
            .saved_openings
            .next_event(&mut events)
            .await
            .expect("archive completion");
        assert_matches!(&event, AppEvent::ArchiveFinished { .. });
        Box::pin(app.handle_event(&mut tui, &mut server, event)).await?;

        if succeeded {
            assert_eq!(app.agents_overview.visible_thread_ids, [other_id]);
            assert!(
                !app.threads
                    .input_states
                    .contains_key(&app.thread_view_key(thread_id))
            );
            assert!(!app.threads.dynamic_tool_tasks.contains_key(&tool_key));
        } else {
            let task = app
                .threads
                .dynamic_tool_tasks
                .remove(&tool_key)
                .expect("tool still running")
                .task
                .expect("running job");
            assert!(!task.is_finished());
            task.abort();
            let frame = render_bottom_popup(&app.chat_widget, /*width*/ 120);
            let error = &frame[frame
                .find("  Unable to complete action")
                .expect("expected archive error dialog")..];
            insta::assert_snapshot!(error, @"
              Unable to complete action
              Failed to archive thread 11111111-1111-4111-8111-111111111111: failed to archive session


            › 1. Return to command center

              enter select · esc back
            ");
            assert!(app.agents_overview.visible_thread_ids.contains(&thread_id));
            assert_eq!(
                app.threads
                    .input_states
                    .get(&app.thread_view_key(thread_id)),
                Some(&input)
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn archive_shows_progress_and_keeps_the_session_when_side_chat_cleanup_fails() -> Result<()> {
    archive_progress_scenario(/*owned_screen*/ false).await
}

#[tokio::test]
async fn fullscreen_archive_progress_handles_terminal_shrink() -> Result<()> {
    archive_progress_scenario(/*owned_screen*/ true).await
}

async fn archive_progress_scenario(owned_screen: bool) -> Result<()> {
    use codex_app_server_client::AppServerClient;
    use codex_app_server_client::CloudClient;
    use codex_app_server_client::CloudOperation;

    let (mut app, _events, _ops) = make_test_app_with_channels().await;
    let (client, mut commands, _server_events) = CloudClient::channel(/*capacity*/ 1);
    let mut server = AppServerSession::new(
        crate::backend_id::BackendId::new(),
        AppServerClient::Cloud(client),
        crate::ThreadParamsMode::Remote,
    );
    app.app_server_target = AppServerTarget::Remote {
        endpoint: crate::resolve_remote_addr("ws://127.0.0.1:4500")?,
    };
    let thread_id = ThreadId::new();
    let session = test_thread_session(thread_id, app.config.cwd.to_path_buf());
    app.enqueue_primary_thread_session(session.clone(), Vec::new())
        .await?;
    app.chat_widget.handle_thread_session(session);
    app.chat_widget.insert_str("Unsent draft");
    let side_id = ThreadId::new();
    app.threads
        .side_threads
        .insert(side_id, SideThreadState::new(thread_id));
    let mut tui = crate::tui::test_support::make_test_tui()?;
    if owned_screen {
        tui.set_owned_screen(/*owned*/ true)?;
        tui.terminal
            .resize(Size::new(/*width*/ 80, /*height*/ 37))?;
    }

    let mut archive =
        Box::pin(app.handle_event(&mut tui, &mut server, AppEvent::ArchiveCurrentThread));
    assert!(futures::poll!(archive.as_mut()).is_pending());
    let interrupt = commands.try_recv().expect("side chat interrupt");
    assert!(matches!(
        interrupt.operation,
        CloudOperation::Request(request)
            if matches!(request.as_ref(), ClientRequest::TurnInterrupt { params, .. }
                if params.thread_id == side_id.to_string())
    ));
    interrupt
        .response
        .send(Ok(Ok(serde_json::json!({}))))
        .expect("pending interrupt");
    assert!(futures::poll!(archive.as_mut()).is_pending());
    let unsubscribe = commands.try_recv().expect("side chat unsubscribe");
    assert!(matches!(
        unsubscribe.operation,
        CloudOperation::Request(request)
            if matches!(request.as_ref(), ClientRequest::ThreadUnsubscribe { params, .. }
                if params.thread_id == side_id.to_string())
    ));
    unsubscribe
        .response
        .send(Ok(Err(JSONRPCErrorError {
            code: -32000,
            message: "Unsubscribe rejected".into(),
            data: None,
        })))
        .expect("pending unsubscribe");
    assert_matches!(archive.await?, AppRunControl::Continue);
    assert!(commands.try_recv().is_err(), "archive must not be sent");

    // The handler drew this frame before it waited for either cleanup reply.
    let rendered = buffer_text(tui.terminal.previous_buffer());
    insta::assert_snapshot!(
        rendered
            .lines()
            .find(|line| line.contains("Archiving"))
            .expect("archive progress hint")
            .trim(),
        @"Archiving…"
    );
    assert_eq!(app.current_displayed_thread_id(), Some(thread_id));
    assert!(app.threads.side_threads.contains_key(&side_id));
    assert_eq!(
        app.chat_widget.composer_draft_snapshot().text,
        "Unsent draft"
    );
    assert!(!render_bottom_popup(&app.chat_widget, /*width*/ 80).contains("Archiving"));
    if owned_screen {
        tui.set_owned_screen(/*owned*/ false)?;
    }
    Ok(())
}

#[tokio::test]
async fn archive_current_thread_returns_to_agents() -> Result<()> {
    let endpoint = crate::resolve_remote_addr("ws://127.0.0.1:4500")?;
    for (target, attachment, side_exists) in [
        AppServerTarget::LocalDaemon {
            allow_embedded_fallback: true,
            endpoint: endpoint.clone(),
        },
        AppServerTarget::Remote { endpoint },
    ]
    .into_iter()
    .flat_map(|target| {
        [
            (ThreadEventAttachment::Live, true),
            (ThreadEventAttachment::ReplayOnly, true),
            (ThreadEventAttachment::ReplayOnly, false),
        ]
        .map(|(attachment, side_exists)| (target.clone(), attachment, side_exists))
    }) {
        let (mut app, _codex_home) = make_history_test_app().await?;
        let thread_id =
            create_history_rollout(&app.config, ThreadHistoryMode::Legacy, "archive me")?;
        let (mut server, requests, proxy) = if matches!(&target, AppServerTarget::Remote { .. }) {
            start_recording_remote_app_server(&app.config).await?
        } else {
            start_recording_app_server(
                &app.config,
                /*blocked_thread_list*/ None,
                /*failed_thread_name*/ None,
            )
            .await?
        };
        let resumed = server
            .resume_thread(
                &app.local_settings,
                app.config.clone(),
                thread_id,
                crate::app_server_session::ResumeModelSettings::RestoreFromThread,
            )
            .await?;
        let side_id = if side_exists {
            let mut side_config = app.config.clone();
            side_config.ephemeral = true;
            server
                .fork_side_thread(
                    &app.local_settings,
                    side_config,
                    /*parent_permissions*/ None,
                    thread_id,
                    /*selected_profile*/ None,
                    crate::app_server_session::SideChatStorage::Temporary,
                )
                .await?
                .session
                .thread_id
        } else {
            // The saved side transcript outlived its ephemeral server thread.
            ThreadId::new()
        };
        if attachment == ThreadEventAttachment::ReplayOnly {
            app.ensure_thread_channel(side_id).mark_replay_only();
        }
        app.threads
            .side_threads
            .insert(side_id, SideThreadState::new(thread_id));
        app.app_server_target = target;
        app.enqueue_primary_thread_session(resumed.session.clone(), resumed.turns)
            .await?;
        app.chat_widget.handle_thread_session(resumed.session);
        app.chat_widget.insert_str("Unsent archived draft");
        let mut tui = crate::tui::test_support::make_test_tui()?;
        let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
        app.app_event_tx = AppEventSender::new(tx);

        assert_matches!(
            Box::pin(app.handle_event(&mut tui, &mut server, AppEvent::ArchiveCurrentThread))
                .await?,
            AppRunControl::Continue
        );
        let mut archived = false;
        let mut refreshed = false;
        while !archived || !refreshed {
            let event = tokio::time::timeout(
                Duration::from_secs(/*secs*/ 5),
                app.saved_openings.next_event(&mut events),
            )
            .await?
            .expect("expected archive completion and command center refresh");
            match &event {
                AppEvent::ArchiveFinished { result, .. } => {
                    assert_eq!(*result, Ok(()));
                    archived = true;
                }
                AppEvent::AgentsOverviewThreadsLoaded { .. } => refreshed = true,
                _ => {}
            }
            Box::pin(app.handle_event(&mut tui, &mut server, event)).await?;
        }
        assert!(
            app.agents_overview
                .initialized
                .contains(&server.backend_id())
        );
        assert_eq!(
            (
                app.active_thread_id(),
                app.root_thread_id(),
                app.chat_widget.thread_id()
            ),
            (None, None, None)
        );
        assert!(!app.threads.overview.threads.contains_key(&thread_id));
        assert!(app.threads.thread_event_channels.is_empty());
        assert!(app.threads.side_threads.is_empty());
        assert_eq!(
            recorded_params(&requests, "thread/unsubscribe"),
            vec![serde_json::json!({"threadId": side_id.to_string()})]
        );
        assert_eq!(
            recorded_params(&requests, "turn/interrupt"),
            vec![serde_json::json!({"threadId": side_id.to_string(), "turnId": ""})]
        );
        assert!(app.chat_widget.composer_is_empty());
        assert_eq!(
            recorded_params(&requests, "thread/archive"),
            vec![serde_json::json!({"threadId": thread_id.to_string()})]
        );
        assert!(app.agents_overview_has_focus());
        server.shutdown().await?;
        proxy.await??;
    }
    Ok(())
}

#[tokio::test]
async fn local_daemon_registers_approval_gated_mcp_tools_for_both_start_paths() -> Result<()> {
    boxed_future!(local_daemon_registers_approval_gated_mcp_tools_for_both_start_paths_scenario())
        .await
}

async fn local_daemon_registers_approval_gated_mcp_tools_for_both_start_paths_scenario()
-> Result<()> {
    let (mut app, mut events, _ops) = Box::pin(make_test_app_with_channels()).await;
    // Invalid optional worktree settings must preserve both daemon start paths.
    let codex_home = tempdir()?;
    app.config.codex_home = codex_home.path().to_path_buf().abs();
    app.config.sqlite = SqliteConfig::new_for_testing(codex_home.path().abs());
    std::fs::write(
        codex_home.path().join("config.toml"),
        "web_search = \"disabled\"\n[desktop]\ngit-worktree-root = 'relative'\n",
    )?;
    // Keep the large lifecycle futures off the Windows test thread's stack.
    let (mut app_server, mut requests, mut proxy) = Box::pin(start_recording_app_server(
        &app.config,
        /*blocked_thread_list*/ None,
        /*failed_thread_name*/ None,
    ))
    .await?;
    let sender = app.app_event_tx.for_backend(app_server.backend_id());
    app.backend_registry.cloud_task_routing = sender.cloud_task_routing.clone();
    Box::pin(app_server.start_dynamic_tool_mcp(
        app.config.clone(),
        /*source_config*/ Default::default(),
        /*workspace_enabled*/ false,
        sender,
        app.dynamic_tool_status_updates.clone(),
    ))
    .await?;

    let started = Box::pin(app_server.start_thread(&app.config)).await?;
    let thread_id = started.session.thread_id;
    assert!(started.task_tools_available);
    assert!(app_server.task_tools_available(thread_id));
    let startup = crate::app_server_session::start_thread_with_request_handle(
        app_server.request_handle(),
        &app.local_settings,
        app.config.clone(),
        crate::app_server_session::ThreadParamsMode::Embedded,
        /*remote_cwd_override*/ None,
        app_server.thread_tool_transport(),
        crate::app_server_session::StartupLaunchChoices::default(),
    )
    .await?;
    assert!(startup.task_tools_available);

    let inventory: codex_app_server_protocol::ListMcpServerStatusResponse = app_server
        .request_handle()
        .request_typed(ClientRequest::McpServerStatusList {
            request_id: AppServerRequestId::String("tui-tool-inventory".to_string()),
            params: codex_app_server_protocol::ListMcpServerStatusParams {
                connector_id: None,
                environment_id: None,
                server_name: None,
                cursor: None,
                limit: None,
                detail: Some(codex_app_server_protocol::McpServerStatusDetail::ToolsAndAuthOnly),
                thread_id: Some(thread_id.to_string()),
            },
        })
        .await?;
    let tools = &inventory
        .data
        .iter()
        .find(|server| server.name == "codex_tui")
        .expect("local daemon must connect to the TUI MCP server")
        .tools;
    assert_eq!(tools.len(), 9);
    for tool in crate::dynamic_tools::DELEGATION_TOOLS {
        assert!(tools.contains_key(tool));
    }
    assert!(
        !tools["create_thread"]
            .input_schema
            .get("properties")
            .and_then(serde_json::Value::as_object)
            .is_some_and(|properties| properties.contains_key("permissions"))
    );

    let starts = recorded_params(&requests, "thread/start");
    assert_eq!(starts.len(), 2);
    for params in &starts {
        assert_eq!(params["dynamicTools"], serde_json::Value::Null);
        assert_eq!(params["config"].get("web_search"), None);
        let server = &params["config"]["mcp_servers.codex_tui"];
        assert!(
            server["url"]
                .as_str()
                .is_some_and(|url| url.starts_with("http://127.0.0.1:"))
        );
        assert!(
            server["http_headers"]["Authorization"]
                .as_str()
                .is_some_and(|header| header.starts_with("Bearer "))
        );
        assert_eq!(server["default_tools_approval_mode"], "approve");
        for tool in crate::dynamic_tools::DELEGATION_TOOLS {
            assert_eq!(server["tools"][tool]["approval_mode"], "prompt");
        }
    }

    let server_config =
        |params: &serde_json::Value| params["config"]["mcp_servers.codex_tui"].clone();
    let token = |params: &serde_json::Value| {
        server_config(params)["http_headers"]["Authorization"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    assert!(token(&starts[0]) != token(&starts[1]));
    let mcp_url = starts[0]["config"]["mcp_servers.codex_tui"]["url"]
        .as_str()
        .expect("MCP server URL");
    let unauthorized = codex_http_client::HttpClientBuilder::new()
        .build_direct()?
        .post(mcp_url)
        .send()
        .await?;
    assert_eq!(unauthorized.status().as_u16(), 401);

    app.config
        .web_search_mode
        .set(codex_protocol::config_types::WebSearchMode::Disabled)?;
    let delegation_source = create_history_rollout(
        &app.config,
        ThreadHistoryMode::Legacy,
        "Approved task source",
    )?;
    Box::pin(app_server.resume_thread(
        &app.local_settings,
        app.config.clone(),
        delegation_source,
        crate::app_server_session::ResumeModelSettings::RestoreFromThread,
    ))
    .await?;
    let resumed = recorded_params(&requests, "thread/resume")
        .pop()
        .expect("resumed task request");
    assert!(token(&resumed) != token(&starts[0]));
    let mut attachment = app_server.attachment_view(delegation_source);
    Box::pin(attachment.resume_thread(
        &app.local_settings,
        app.config.clone(),
        delegation_source,
        crate::app_server_session::ResumeModelSettings::PreserveExistingThread,
    ))
    .await?;
    let reattached = recorded_params(&requests, "thread/resume")
        .pop()
        .expect("reattached task request");
    assert!(server_config(&reattached) == server_config(&resumed));
    Box::pin(app_server.fork_thread(&app.local_settings, app.config.clone(), delegation_source))
        .await?;
    let forked = recorded_params(&requests, "thread/fork")
        .pop()
        .expect("forked task request");
    assert!(token(&forked) != token(&resumed));
    let authorization = token(&resumed);
    let client = codex_http_client::HttpClientBuilder::new().build_direct()?;
    let call_as = |id: u32, caller: ThreadId, tool: &'static str, arguments: serde_json::Value| {
        client
            .post(mcp_url)
            .header("Authorization", &authorization)
            .header("Accept", "application/json, text/event-stream")
            .header("MCP-Protocol-Version", "2026-07-28")
            .header("MCP-Method", "tools/call")
            .header("MCP-Name", tool)
            .json(&serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/call",
                "params": {
                    "name": tool,
                    "arguments": arguments,
                    "_meta": {
                        "threadId": caller,
                        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                        "io.modelcontextprotocol/clientCapabilities": {}
                    }
                }
            }))
    };
    // The credential belongs to delegation_source. Claiming the other legitimate
    // local caller in MCP metadata must fail before the app looks up its grants.
    let forged = call_as(
        4,
        thread_id,
        "read_thread",
        serde_json::json!({"threadId": startup.session.thread_id}),
    )
    .send()
    .await?
    .text()
    .await?;
    assert!(forged.contains("Unverified task caller"), "{forged}");
    let call_tool = |id, tool, arguments| call_as(id, delegation_source, tool, arguments);
    let valid = call_tool(5, "read_thread", serde_json::json!({"threadId": thread_id}))
        .send()
        .await?
        .text()
        .await?;
    assert!(valid.contains("schemaVersion"), "{valid}");
    // The UI loop isn't draining events (as when an external editor has focus).
    // A local-only read must not enqueue a Cloud lookup and wait for its timeout.
    assert!(
        !std::iter::from_fn(|| events.try_recv().ok())
            .any(|event| matches!(event, AppEvent::ResolveCloudTaskRead { .. }))
    );
    let (cloud, _commands, _inbox) = crate::app::agents_overview::tests::overview_session_stub(
        crate::backend_id::BackendId::new(),
        crate::ThreadParamsMode::Cloud,
    );
    app.backend_registry.connect(&cloud);
    let read = call_tool(6, "read_thread", serde_json::json!({"threadId": thread_id})).send();
    let (response, ()) = tokio::join!(read, async {
        let Some(AppEvent::ResolveCloudTaskRead {
            caller,
            target,
            reply,
            ..
        }) = events.recv().await
        else {
            panic!("expected routing after discovery");
        };
        assert_eq!(caller, app_server.backend_id().thread(delegation_source));
        assert_eq!(target, thread_id);
        assert!(reply.send(Ok(None)).is_ok());
    });
    assert!(response?.text().await?.contains("schemaVersion"));
    app.backend_registry.disconnect(cloud.backend_id());
    let transport = app_server.thread_tool_transport();
    let crate::dynamic_tools_mcp::ThreadToolTransport::Mcp(tool_server) = &transport else {
        panic!("expected the daemon task-tool bridge");
    };
    tool_server.suspend();
    let paused = call_tool(0, "list_threads", serde_json::json!({}))
        .send()
        .await?
        .text()
        .await?;
    assert!(
        paused.contains("TUI is reconnecting; tool was not sent"),
        "{paused}"
    );
    let (replacement, replacement_requests, replacement_proxy) =
        Box::pin(start_recording_app_server(
            &app.config,
            /*blocked_thread_list*/ None,
            /*failed_thread_name*/ None,
        ))
        .await?;
    let (new_tx, new_rx) = mpsc::unbounded_channel();
    let new_sender = AppEventSender::new(new_tx);
    drop(events);
    let mut events = new_rx;
    assert!(app.app_event_tx.channel().is_closed());
    tool_server.reconnect(replacement.request_handle(), new_sender);
    let previous = std::mem::replace(
        &mut app_server,
        replacement.with_thread_tool_transport(transport),
    );
    previous.shutdown().await?;
    proxy.await??;
    requests = replacement_requests;
    proxy = replacement_proxy;
    // The same MCP URL and credentials now use the new connection and event receiver.
    let response = call_tool(1, "list_threads", serde_json::json!({}))
        .send()
        .await?;
    let status = response.status();
    let response = response.text().await?;
    assert!(status.is_success(), "{status}: {response}");
    assert!(response.contains("threads"), "{response}");

    let mut creation = tokio::spawn(
        call_tool(
            2,
            "create_thread",
            serde_json::json!({"prompt": "Start an approved task"}),
        )
        .send(),
    );
    let registration = tokio::select! {
        event = events.recv() => event.expect("approved MCP task must register before starting"),
        response = &mut creation => {
            let response = response??;
            panic!("MCP task creation completed without registration: {}", response.text().await?);
        }
        _ = tokio::time::sleep(std::time::Duration::from_secs(/*secs*/ 5)) => {
            panic!("timed out waiting for MCP task registration");
        }
    };
    let AppEvent::DynamicToolThreadStarted {
        backend_id: _,
        thread,
        task_tools_available,
        registered,
    } = registration
    else {
        panic!("expected the MCP-created task to register")
    };
    let child_thread_id = ThreadId::from_string(&thread.id)?;
    assert!(task_tools_available);
    assert!(registered.send(()).is_ok());
    let created = creation.await??;
    assert!(created.status().is_success());
    assert!(created.text().await?.contains(&child_thread_id.to_string()));
    let child = recorded_params(&requests, "thread/start")
        .pop()
        .expect("MCP child thread/start request");
    assert_eq!(child["dynamicTools"], serde_json::Value::Null);
    assert!(child["config"]["web_search"].is_null());
    assert!(token(&child) != authorization);
    // Fork another task: this synthetic MCP call has no active turn to cut before.
    let fork_source =
        create_history_rollout(&app.config, ThreadHistoryMode::Legacy, "Task to fork")?;
    let forked = tokio::spawn(
        call_tool(
            3,
            "fork_thread",
            serde_json::json!({"threadId": fork_source}),
        )
        .send(),
    );
    let mut registered_ids = Vec::new();
    let mut tui = crate::tui::test_support::make_test_tui()?;
    for _ in 0..2 {
        let registration = tokio::time::timeout(Duration::from_secs(/*secs*/ 5), events.recv())
            .await?
            .expect("fork registration event");
        let AppEvent::DynamicToolThreadStarted { thread, .. } = &registration else {
            panic!("expected the MCP fork to register")
        };
        let forked_thread_id = ThreadId::from_string(&thread.id)?;
        let expected_thread = thread.clone();
        if registered_ids.is_empty() {
            assert!(recorded_params(&requests, "thread/fork").is_empty());
        }
        Box::pin(app.handle_event(&mut tui, &mut app_server, registration)).await?;
        assert_eq!(
            app.threads.overview.threads[&forked_thread_id],
            Some(expected_thread)
        );
        registered_ids.push(forked_thread_id);
    }
    assert_eq!(registered_ids[0], fork_source);
    let forked_thread_id = registered_ids[1];
    let forked = forked.await??;
    assert!(forked.status().is_success());
    assert!(forked.text().await?.contains(&forked_thread_id.to_string()));
    let forked = recorded_params(&requests, "thread/fork")
        .pop()
        .expect("MCP-created fork request");
    assert!(token(&forked) != authorization && token(&forked) != token(&child));

    app_server.shutdown().await?;
    proxy.await??;
    Ok(())
}

#[tokio::test]
async fn local_mcp_respects_configured_servers_and_managed_requirements() -> Result<()> {
    for name_taken in [false, true] {
        let (app, codex_home) = make_history_test_app().await?;
        if name_taken {
            std::fs::write(
                codex_home.path().join("config.toml"),
                "[mcp_servers.codex_tui]\ncommand = 'user-helper'\nenabled = false",
            )?;
        }
        let requirements_path = codex_home.path().join("requirements.toml");
        std::fs::write(&requirements_path, "[mcp_servers]")?;
        let (mut app_server, requests, proxy) = start_recording_app_server_with_history(
            &app.config,
            HistoryCapabilities::Current,
            /*blocked_thread_list*/ None,
            /*failed_thread_name*/ None,
            crate::app_server_session::ThreadParamsMode::Embedded,
            LoaderOverrides {
                system_requirements_path: Some(requirements_path),
                ..LoaderOverrides::without_managed_config_for_tests()
            },
        )
        .await?;
        let result = app_server
            .start_dynamic_tool_mcp(
                app.config.clone(),
                /*source_config*/ Default::default(),
                /*workspace_enabled*/ false,
                app.app_event_tx.clone(),
                app.dynamic_tool_status_updates.clone(),
            )
            .await;
        assert_eq!(
            result.err().map(|err| err.kind()),
            name_taken.then_some(std::io::ErrorKind::AlreadyExists)
        );
        let started = app_server.start_thread(&app.config).await?;
        let start = recorded_params(&requests, "thread/start")
            .pop()
            .expect("task start");
        if !name_taken {
            assert!(start["dynamicTools"].is_null());
            assert!(start["config"]["mcp_servers.codex_tui"].is_object());
        } else {
            assert_eq!(
                start["dynamicTools"][0]["tools"].as_array().map(Vec::len),
                Some(6)
            );
            assert!(start["config"]["mcp_servers.codex_tui"].is_null());
        }
        let inventory = crate::app::background_requests::fetch_all_mcp_server_statuses(
            app_server.request_handle(),
            codex_app_server_protocol::McpServerStatusDetail::ToolsAndAuthOnly,
            Some(started.session.thread_id),
        )
        .await?;
        assert!(
            !inventory
                .iter()
                .any(|server| server.name == "codex_tui" && !server.tools.is_empty())
        );
        app_server.shutdown().await?;
        proxy.await??;
    }
    Ok(())
}

#[tokio::test]
async fn older_external_server_starts_without_unsupported_dynamic_tools_or_history() -> Result<()> {
    let (app, _codex_home) = make_history_test_app().await?;
    let (mut app_server, requests, proxy) = start_recording_app_server_with_history(
        &app.config,
        HistoryCapabilities::LegacyDynamicToolsAndHistory,
        /*blocked_thread_list*/ None,
        /*failed_thread_name*/ None,
        crate::app_server_session::ThreadParamsMode::Embedded,
        LoaderOverrides::default(),
    )
    .await?;

    let started = app_server.start_thread(&app.config).await?;
    assert!(!started.task_tools_available);
    assert!(!app_server.task_tools_available(started.session.thread_id));
    let startup = crate::app_server_session::start_thread_with_request_handle(
        app_server.request_handle(),
        &app.local_settings,
        app.config.clone(),
        crate::app_server_session::ThreadParamsMode::Embedded,
        /*remote_cwd_override*/ None,
        app_server.thread_tool_transport(),
        crate::app_server_session::StartupLaunchChoices::default(),
    )
    .await?;
    assert!(!startup.task_tools_available);

    let starts = recorded_params(&requests, "thread/start");
    assert_eq!(starts.len(), 6);
    const ATTEMPTS_PER_START: usize = 3;
    for attempts in starts.as_chunks::<ATTEMPTS_PER_START>().0 {
        assert_eq!(attempts[0]["dynamicTools"][0]["type"], "namespace");
        assert_eq!(attempts[0]["historyMode"], "paginated");
        assert_eq!(attempts[1]["dynamicTools"], serde_json::Value::Null);
        assert_eq!(attempts[1]["historyMode"], "paginated");
        assert_eq!(attempts[2]["dynamicTools"], serde_json::Value::Null);
        assert_eq!(attempts[2]["historyMode"], serde_json::Value::Null);
    }

    app_server.shutdown().await?;
    proxy.await??;
    Ok(())
}

#[tokio::test]
async fn embedded_server_dispatches_only_its_own_dynamic_tools() -> Result<()> {
    let (mut app, mut events, _ops) = make_test_app_with_channels().await;
    let codex_home = tempdir()?;
    app.config.codex_home = codex_home.path().to_path_buf().abs();
    app.config.sqlite = SqliteConfig::new_for_testing(codex_home.path().abs());
    let app_server = crate::start_embedded_app_server_for_picker(&app.config).await?;
    for (id, namespace, expected_success) in [(100, "codex_app", false), (101, "codex_tui", true)] {
        app.handle_app_server_event(
            &app_server,
            codex_app_server_client::AppServerEvent::ServerRequest(Box::new(
                ServerRequest::DynamicToolCall {
                    request_id: AppServerRequestId::Integer(id),
                    params: codex_app_server_protocol::DynamicToolCallParams {
                        supported_result_format: None,
                        thread_id: "thread-1".to_string(),
                        turn_id: "turn-1".to_string(),
                        call_id: "call-1".to_string(),
                        namespace: Some(namespace.to_string()),
                        tool: "list_threads".to_string(),
                        arguments: serde_json::json!({}),
                    },
                },
            )),
        )
        .await;
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        app.app_event_tx = AppEventSender::new(tx);
        drop(events);
        events = rx;
        let completion = app.saved_openings.next_event(&mut events);
        let AppEvent::DynamicToolCallCompleted { response, .. } =
            tokio::time::timeout(Duration::from_secs(5), completion)
                .await?
                .expect("embedded dynamic calls must receive a response")
        else {
            panic!("expected a dynamic tool response")
        };
        assert_eq!(response.success, expected_success);
    }
    app_server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn dynamic_tool_requests_ignore_other_namespaces_and_dispatch_tui_namespace() -> Result<()> {
    use HistoryCapabilities::ConfigReadUnsupported;
    use HistoryCapabilities::Current;
    use codex_app_server_protocol::AuthMode::ApiKey;
    use codex_app_server_protocol::AuthMode::Chatgpt;

    let on = Some(true);
    let blue = Some("daybreakBlue");
    for (
        rollout_enabled,
        auth_mode,
        api_key_cyber_access_programs,
        configured_daybreak,
        history_capabilities,
        expected_program,
    ) in [
        (true, Chatgpt, false, on, Current, blue),
        (true, Chatgpt, false, None, Current, blue),
        (false, Chatgpt, false, on, Current, None),
        (true, ApiKey, false, on, Current, None),
        (true, ApiKey, true, on, Current, blue),
        (true, ApiKey, false, None, Current, None),
        (true, ApiKey, true, None, Current, None),
        (
            true,
            Chatgpt,
            false,
            on,
            ConfigReadUnsupported(-32601),
            None,
        ),
        (
            true,
            Chatgpt,
            false,
            on,
            ConfigReadUnsupported(-32600),
            None,
        ),
        (
            true,
            Chatgpt,
            false,
            None,
            HistoryCapabilities::MissingDaybreakMetadata,
            None,
        ),
    ] {
        boxed_future!(check_dynamic_tool_requests(
            rollout_enabled,
            auth_mode,
            api_key_cyber_access_programs,
            configured_daybreak,
            history_capabilities,
            expected_program,
        ))
        .await?;
    }
    Ok(())
}

async fn check_dynamic_tool_requests(
    rollout_enabled: bool,
    auth_mode: codex_app_server_protocol::AuthMode,
    api_key_cyber_access_programs: bool,
    configured_daybreak: Option<bool>,
    history_capabilities: HistoryCapabilities,
    expected_program: Option<&str>,
) -> Result<()> {
    let (mut app, mut events, _ops) = make_test_app_with_channels().await;
    app.saved_openings.tx = app.app_event_tx.clone();
    app.config
        .features
        .set_enabled(Feature::CliDaybreak, rollout_enabled)?;
    let codex_home = tempdir()?;
    let backend = wiremock::MockServer::start().await;
    let backend_url = format!("{}/backend-api", backend.uri());
    let api_url = format!("{}/v1", backend.uri());
    app.config.model_provider.base_url = Some(api_url.clone());
    app.config.codex_home = codex_home.path().to_path_buf().abs();
    app.config.sqlite = SqliteConfig::new_for_testing(codex_home.path().abs());
    let mut catalog = codex_models_manager::bundled_models_response()?;
    for model in &mut catalog.models {
        model.available_access_programs =
            Some(codex_protocol::openai_models::ModelAccessPrograms {
                daybreak_availability: Default::default(),
                has_unknown_cyber_programs: false,
                cyber: vec![codex_protocol::turn_input::CyberAccessProgram::DaybreakBlue],
            });
    }
    let catalog_path = codex_home.path().join("models.json");
    std::fs::write(&catalog_path, serde_json::to_vec(&catalog)?)?;
    // The server's target-thread config may differ from the launching TUI's defaults.
    let daybreak = configured_daybreak
        .map(|enabled| format!("daybreak = {enabled}\n"))
        .unwrap_or_default();
    std::fs::write(
        codex_home.path().join("config.toml"),
        format!(
            "{daybreak}model_catalog_json = {:?}\nchatgpt_base_url = {backend_url:?}\ncli_auth_credentials_store = \"file\"\nopenai_base_url = {api_url:?}\nfeatures.cli_daybreak = {rollout_enabled}\nfeatures.api_key_cyber_access_programs = {api_key_cyber_access_programs}\n",
            catalog_path.display().to_string()
        ),
    )?;
    app.config.chatgpt_base_url = backend_url;
    app.config.model_catalog = Some(catalog);
    app.config.cli_auth_credentials_store_mode = codex_login::AuthCredentialsStoreMode::File;
    app_test_support::write_chatgpt_auth(
        codex_home.path(),
        app_test_support::ChatGptAuthFixture::new("test-token")
            .chatgpt_user_id("test-user")
            .plan_type("plus"),
        codex_login::AuthCredentialsStoreMode::File,
    )
    .expect("write fixture auth");
    if auth_mode == codex_app_server_protocol::AuthMode::ApiKey {
        codex_login::login_with_api_key(
            codex_home.path(),
            "test-key",
            codex_login::AuthCredentialsStoreMode::File,
            codex_login::AuthKeyringBackendKind::default(),
        )?;
    }
    app.config
        .permissions
        .set_permission_profile(PermissionProfile::workspace_write_with(
            &[app.config.cwd.clone()],
            codex_protocol::permissions::NetworkSandboxPolicy::Restricted,
            /*exclude_tmpdir_env_var*/ true,
            /*exclude_slash_tmp*/ true,
        ))?;
    let (mut app_server, requests, proxy) = start_recording_app_server_with_history(
        &app.config,
        history_capabilities,
        /*blocked_thread_list*/ None,
        /*failed_thread_name*/ Some("Unavailable name"),
        crate::app_server_session::ThreadParamsMode::Embedded,
        LoaderOverrides::without_managed_config_for_tests(),
    )
    .await?;
    let thread_id = app_server
        .start_thread(&app.config)
        .await?
        .session
        .thread_id
        .to_string();

    for namespace in [Some("codex_app"), None] {
        app.handle_app_server_event(
            &app_server,
            codex_app_server_client::AppServerEvent::ServerRequest(Box::new(
                ServerRequest::DynamicToolCall {
                    request_id: AppServerRequestId::Integer(100),
                    params: codex_app_server_protocol::DynamicToolCallParams {
                        supported_result_format: None,
                        thread_id: thread_id.clone(),
                        turn_id: "turn-1".to_string(),
                        call_id: "call-1".to_string(),
                        namespace: namespace.map(str::to_string),
                        tool: "list_threads".to_string(),
                        arguments: serde_json::json!({}),
                    },
                },
            )),
        )
        .await;
        assert!(events.try_recv().is_err());
    }

    app.handle_app_server_event(
        &app_server,
        codex_app_server_client::AppServerEvent::ServerRequest(Box::new(
            ServerRequest::DynamicToolCall {
                request_id: AppServerRequestId::Integer(101),
                params: codex_app_server_protocol::DynamicToolCallParams {
                    supported_result_format: None,
                    thread_id: thread_id.clone(),
                    turn_id: "turn-1".to_string(),
                    call_id: "call-2".to_string(),
                    namespace: Some("codex_tui".to_string()),
                    tool: "list_threads".to_string(),
                    arguments: serde_json::json!({}),
                },
            },
        )),
    )
    .await;

    let event = tokio::time::timeout(std::time::Duration::from_secs(/*secs*/ 5), events.recv())
        .await?
        .expect("dynamic tool completion event");
    let AppEvent::DynamicToolCallCompleted {
        backend_id,
        generation,
        request_id,
        response,
    } = event
    else {
        panic!("expected a dynamic tool completion event")
    };
    assert_eq!(request_id, AppServerRequestId::Integer(101));
    assert!(response.success, "{response:?}");
    let list_requests = recorded_params(&requests, "thread/list");
    assert_eq!(list_requests.len(), 1);
    assert_eq!(list_requests[0]["useStateDbOnly"], true);
    assert_eq!(list_requests[0]["sourceKinds"], serde_json::Value::Null);

    let mut tui = crate::tui::test_support::make_test_tui()?;
    // Box each dispatcher await so this test does not retain its large future inline.
    Box::pin(app.handle_event(
        &mut tui,
        &mut app_server,
        AppEvent::DynamicToolCallCompleted {
            backend_id,
            generation,
            request_id,
            response,
        },
    ))
    .await?;
    let completed = tokio::time::timeout(std::time::Duration::from_secs(/*secs*/ 5), async {
        loop {
            if let Some(response) = recorded_params(&requests, "server/request/response").pop() {
                break response;
            }
            tokio::task::yield_now().await;
        }
    })
    .await?;
    assert_eq!(completed["success"], true);

    app.handle_app_server_event(
        &app_server,
        codex_app_server_client::AppServerEvent::ServerRequest(Box::new(
            ServerRequest::DynamicToolCall {
                request_id: AppServerRequestId::Integer(102),
                params: codex_app_server_protocol::DynamicToolCallParams {
                    supported_result_format: None,
                    thread_id: thread_id.clone(),
                    turn_id: "turn-1".to_string(),
                    call_id: "call-3".to_string(),
                    namespace: Some("codex_tui".to_string()),
                    tool: "set_thread_title".to_string(),
                    arguments: serde_json::json!({"threadId": thread_id, "title": "Renamed"}),
                },
            },
        )),
    )
    .await;
    let AppEvent::DynamicToolCallCompleted { response, .. } =
        tokio::time::timeout(std::time::Duration::from_secs(/*secs*/ 5), events.recv())
            .await?
            .expect("dynamic mutation completion event")
    else {
        panic!("expected a dynamic mutation completion event")
    };
    assert!(response.success, "{response:?}");
    assert_eq!(
        recorded_params(&requests, "thread/name/set")[0]["name"],
        "Renamed"
    );

    for (index, tool) in crate::dynamic_tools::DELEGATION_TOOLS
        .into_iter()
        .enumerate()
    {
        app.handle_app_server_event(
            &app_server,
            codex_app_server_client::AppServerEvent::ServerRequest(Box::new(
                ServerRequest::DynamicToolCall {
                    request_id: AppServerRequestId::String(format!("rejected-{index}")),
                    params: codex_app_server_protocol::DynamicToolCallParams {
                        supported_result_format: None,
                        thread_id: thread_id.clone(),
                        turn_id: "turn-1".to_string(),
                        call_id: format!("rejected-{index}"),
                        namespace: Some("codex_tui".to_string()),
                        tool: tool.to_string(),
                        arguments: serde_json::json!({}),
                    },
                },
            )),
        )
        .await;
        let AppEvent::DynamicToolCallCompleted { response, .. } = events
            .try_recv()
            .expect("legacy delegation call must receive an immediate rejection")
        else {
            panic!("expected a legacy delegation failure response")
        };
        assert!(!response.success);
    }

    let creation_source = create_history_rollout(
        &app.config,
        ThreadHistoryMode::Legacy,
        "Background task source",
    )?;
    app_server
        .resume_thread(
            &app.local_settings,
            app.config.clone(),
            creation_source,
            crate::app_server_session::ResumeModelSettings::RestoreFromThread,
        )
        .await?;
    let project: codex_app_server_protocol::ProjectCreateResponse = app_server
        .request_handle()
        .request_typed(ClientRequest::ProjectCreate {
            request_id: AppServerRequestId::String("create-source-project".to_string()),
            params: codex_app_server_protocol::ProjectCreateParams {
                name: "Source project".to_string(),
                roots: vec![codex_app_server_protocol::ProjectRoot {
                    path: app.config.cwd.clone(),
                }],
                metadata: None,
                idempotency_key: "source-project".to_string(),
            },
        })
        .await?;
    let _: codex_app_server_protocol::ThreadMetadataUpdateResponse = app_server
        .request_handle()
        .request_typed(ClientRequest::ThreadMetadataUpdate {
            request_id: AppServerRequestId::String("assign-source-project".to_string()),
            params: codex_app_server_protocol::ThreadMetadataUpdateParams {
                thread_id: creation_source.to_string(),
                project_id: Some(project.project.id.clone()),
                daybreak_enabled: Some(false),
                git_info: None,
            },
        })
        .await?;
    let source_settings: codex_app_server_protocol::ThreadResumeResponse = app_server
        .request_handle()
        .request_typed(ClientRequest::ThreadResume {
            request_id: AppServerRequestId::String("read-source-sandbox".to_string()),
            params: codex_app_server_protocol::ThreadResumeParams {
                thread_id: creation_source.to_string(),
                ..codex_app_server_protocol::ThreadResumeParams::default()
            },
        })
        .await?;
    let source_sandbox = if source_settings.active_permission_profile.is_some() {
        serde_json::Value::Null
    } else {
        serde_json::to_value(source_settings.sandbox)?
    };
    dynamic_tool_test_support::spawn_approved_task_tool_call(
        &app,
        &app_server,
        AppServerRequestId::Integer(103),
        codex_app_server_protocol::DynamicToolCallParams {
            supported_result_format: None,
            thread_id: creation_source.to_string(),
            turn_id: "turn-1".to_string(),
            call_id: "call-4".to_string(),
            namespace: Some("codex_tui".to_string()),
            tool: "create_thread".to_string(),
            arguments: serde_json::json!({
                "prompt": "Check <main> & report",
                "title": "Unavailable name"
            }),
        },
    );
    let registration =
        tokio::time::timeout(std::time::Duration::from_secs(/*secs*/ 5), events.recv())
            .await?
            .expect("background task registration event");
    let AppEvent::DynamicToolThreadStarted {
        backend_id,
        thread,
        task_tools_available,
        registered,
    } = registration
    else {
        panic!("expected background task registration before its first turn: {registration:?}")
    };
    assert!(recorded_params(&requests, "turn/start").is_empty());
    let created_thread_id = ThreadId::from_string(&thread.id)?;
    let expected_thread = thread.clone();
    app.backend_registry.disconnect(app_server.backend_id());
    let (stale_ack, receipt) = tokio::sync::oneshot::channel();
    let stale = AppEvent::DynamicToolThreadStarted {
        backend_id,
        thread: thread.clone(),
        task_tools_available,
        registered: stale_ack,
    };
    Box::pin(app.handle_event(&mut tui, &mut app_server, stale)).await?;
    assert!(receipt.await.is_err());
    assert_eq!(app.backend_registry.owner(created_thread_id), None);
    app.backend_registry.connect(&app_server);
    Box::pin(app.handle_event(
        &mut tui,
        &mut app_server,
        AppEvent::DynamicToolThreadStarted {
            backend_id,
            thread,
            task_tools_available,
            registered,
        },
    ))
    .await?;
    assert_eq!(
        app.threads.overview.threads[&created_thread_id],
        Some(expected_thread)
    );
    assert!(
        app.threads
            .overview
            .dispatched_requests
            .contains_key(&created_thread_id)
    );
    assert!(app_server.task_tools_available(created_thread_id));
    let AppEvent::DynamicToolCallCompleted { response, .. } =
        tokio::time::timeout(std::time::Duration::from_secs(/*secs*/ 5), events.recv())
            .await?
            .expect("background task creation completion")
    else {
        panic!("expected a background task completion event")
    };
    assert!(response.success, "{response:?}");
    assert_eq!(
        recorded_params(&requests, "thread/start")
            .last()
            .expect("background task creation")["projectId"],
        project.project.id
    );
    assert_eq!(
        recorded_params(&requests, "thread/start").last().unwrap()["daybreakEnabled"],
        serde_json::json!(
            configured_daybreak.filter(|_| rollout_enabled && history_capabilities == HistoryCapabilities::Current)
        )
    );
    assert_eq!(
        recorded_params(&requests, "thread/start")
            .last()
            .expect("background task creation")["permissions"],
        serde_json::json!(
            source_settings
                .active_permission_profile
                .map(|profile| profile.id)
        )
    );
    let turn = recorded_params(&requests, "turn/start")
        .pop()
        .expect("background task turn request");
    assert_eq!(
        turn["cyberAccessProgram"],
        serde_json::json!(expected_program)
    );
    assert_eq!(turn["input"], serde_json::json!([]));
    assert_eq!(
        turn["toolOutput"],
        serde_json::json!({
            "name": "create_thread",
            "namespace": "codex_tui",
            "kind": "delegation",
            "retain": true,
            "output": format!(
                "<codex_delegation>\n  <source_thread_id>{creation_source}</source_thread_id>\n  <input>Check &lt;main&gt; &amp; report</input>\n</codex_delegation>"
            )
        })
    );
    assert_eq!(turn["sandboxPolicy"], source_sandbox);
    app.handle_app_server_event(
        &app_server,
        codex_app_server_client::AppServerEvent::ServerRequest(Box::new(exec_approval_request(
            created_thread_id,
            "turn-2",
            "item-1",
            /*approval_id*/ None,
        ))),
    )
    .await;
    assert_eq!(
        app.threads.overview.dispatched_requests[&created_thread_id].len(),
        1
    );

    let config_path = codex_home.path().join("config.toml");
    let config = std::fs::read_to_string(&config_path)?;
    if configured_daybreak.is_some() {
        std::fs::write(
            &config_path,
            config.replacen("daybreak = true", "daybreak = false", 1),
        )?;
    } else if auth_mode == codex_app_server_protocol::AuthMode::ApiKey {
        // Refreshed settings can advertise forwarding on a running session that started without it.
        std::fs::write(
            &config_path,
            config.replace(
                "features.api_key_cyber_access_programs = false",
                "features.api_key_cyber_access_programs = true",
            ),
        )?;
    }

    dynamic_tool_test_support::spawn_approved_task_tool_call(
        &app,
        &app_server,
        AppServerRequestId::Integer(104),
        codex_app_server_protocol::DynamicToolCallParams {
            supported_result_format: None,
            thread_id: thread_id.clone(),
            turn_id: "turn-1".to_string(),
            call_id: "call-5".to_string(),
            namespace: Some("codex_tui".to_string()),
            tool: "send_message_to_thread".to_string(),
            arguments: serde_json::json!({
                "threadId": created_thread_id,
                "prompt": "Follow <up> & report"
            }),
        },
    );
    let AppEvent::DynamicToolThreadStarted {
        backend_id,
        thread,
        task_tools_available,
        registered,
    } = tokio::time::timeout(std::time::Duration::from_secs(/*secs*/ 5), events.recv())
        .await?
        .expect("follow-up task registration event")
    else {
        panic!("expected follow-up task registration before its next turn")
    };
    assert_eq!(ThreadId::from_string(&thread.id)?, created_thread_id);
    assert_eq!(recorded_params(&requests, "turn/start").len(), 1);
    Box::pin(app.handle_event(
        &mut tui,
        &mut app_server,
        AppEvent::DynamicToolThreadStarted {
            backend_id,
            thread,
            task_tools_available,
            registered,
        },
    ))
    .await?;
    let AppEvent::DynamicToolCallCompleted { response, .. } =
        tokio::time::timeout(std::time::Duration::from_secs(/*secs*/ 5), events.recv())
            .await?
            .expect("follow-up task completion")
    else {
        panic!("expected a follow-up task completion event")
    };
    assert!(response.success, "{response:?}");
    let turn = &recorded_params(&requests, "turn/start")[1];
    assert_eq!(
        turn["cyberAccessProgram"],
        serde_json::json!(expected_program)
    );
    assert_eq!(turn["input"], serde_json::json!([]));
    assert_eq!(
        turn["toolOutput"],
        serde_json::json!({
            "name": "send_message_to_thread",
            "namespace": "codex_tui",
            "kind": "delegation",
            "retain": true,
            "output": format!(
                "<codex_delegation>\n  <source_thread_id>{thread_id}</source_thread_id>\n  <input>Follow &lt;up&gt; &amp; report</input>\n</codex_delegation>"
            )
        })
    );

    app.threads.dynamic_tool_tasks.insert(
        (app_server.backend_id(), AppServerRequestId::Integer(105)),
        dynamic_tool_tasks::DynamicToolTask {
            source: thread_id,
            deferred: None,
            generation: uuid::Uuid::new_v4(),
            reply: app_server
                .request_handle()
                .server_request_reply_handle(AppServerRequestId::Integer(105)),
            task: Some(AbortOnDropHandle::new(tokio::spawn(std::future::pending()))),
        },
    );
    assert_matches!(
        app.handle_exit_mode(&mut app_server, ExitMode::ShutdownFirst)
            .await,
        AppRunControl::Exit(ExitReason::UserRequested)
    );
    let cancelled = tokio::time::timeout(Duration::from_secs(/*secs*/ 5), async {
        loop {
            if let Some(response) = recorded_params(&requests, "server/request/response")
                .into_iter()
                .find(|response| response["success"] == false)
            {
                break response;
            }
            tokio::task::yield_now().await;
        }
    })
    .await?;
    assert_eq!(cancelled["success"], false);
    assert!(app.threads.dynamic_tool_tasks.is_empty());

    app_server.shutdown().await?;
    proxy.await??;
    Ok(())
}

#[tokio::test]
async fn older_pagination_reconciles_review_prompts_across_page_boundaries() -> Result<()> {
    let (mut app, codex_home) = make_history_test_app().await?;
    // The inline scrollback row cap fixes the page boundary around the review marker.
    app.local_settings.transcript_mode = crate::transcript_mode::TranscriptMode::Terminal;
    app.local_settings.tui.alternate_screen = codex_config::types::AltScreenMode::Never;
    app.local_settings.tui.terminal_resize_reflow_max_rows = Some(100);
    let thread_id = create_fake_paginated_rollout(
        codex_home.path(),
        "2026-01-02T00-00-00",
        "2026-01-02T00:00:00Z",
        "older visible prompt",
        Some(app.config.model_provider_id.as_str()),
        /*git_info*/ None,
    )
    .map_err(|error| color_eyre::eyre::eyre!("failed to create paginated rollout: {error}"))?;
    let thread_id = ThreadId::from_string(&thread_id)?;
    let path = rollout_path(
        codex_home.path(),
        "2026-01-02T00-00-00",
        &thread_id.to_string(),
    );
    let mut records = std::fs::read_to_string(&path)?
        .lines()
        .map(serde_json::from_str::<serde_json::Value>)
        .collect::<Result<Vec<_>, _>>()?;
    let user_item = |id: &str, text: &str| {
        TurnItem::UserMessage(UserMessageItem {
            id: id.to_string(),
            client_id: None,
            content: vec![CoreUserInput::Text {
                text: text.to_string(),
                text_elements: Vec::new(),
            }],
        })
    };
    let mut items = vec![
        user_item("older-visible-prompt", "older visible prompt"),
        TurnItem::EnteredReviewMode(EnteredReviewModeItem {
            id: "cross-page-review-start".to_string(),
            target: ReviewTarget::UncommittedChanges,
            user_facing_hint: "review started".to_string(),
        }),
        user_item("hidden-review-prompt", "hidden cross-page review prompt"),
    ];
    items.extend((0..97).map(|index| {
        TurnItem::AgentMessage(AgentMessageItem {
            file_environment: None,
            moderation: None,
            id: format!("review-output-{index}"),
            content: vec![AgentMessageContent::Text {
                text: format!("review output {index}"),
            }],
            phase: None,
            memory_citation: None,
            delivery: None,
            questions: None,
            content_format: None,
            rendering: None,
        })
    }));
    items.extend([
        TurnItem::ExitedReviewMode(ExitedReviewModeItem {
            id: "cross-page-review-end".to_string(),
            review_output: None,
        }),
        user_item("newer-visible-prompt", "newer visible prompt"),
    ]);
    let events = std::iter::once(EventMsg::TurnStarted(TurnStartedEvent {
        turn_attribution: None,
        turn_id: "cross-page-review-turn".to_string(),
        client_turn_id: None,
        root_turn_id: None,
        trace_id: None,
        started_at: None,
        model_context_window: None,
        collaboration_mode_kind: Default::default(),
    }))
    .chain(items.into_iter().map(|item| {
        EventMsg::ItemCompleted(ItemCompletedEvent {
            content_token_count: None,
            thread_id,
            turn_id: "cross-page-review-turn".to_string(),
            item,
            started_at_ms: None,
            completed_at_ms: 0,
        })
    }));
    for event in events {
        records.push(serde_json::json!({
            "timestamp": "2026-01-02T00:00:00Z",
            "ordinal": records.len(),
            "type": "event_msg",
            "payload": serde_json::to_value(event)?,
        }));
    }
    let records = records
        .into_iter()
        .map(|record| record.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(path, format!("{records}\n"))?;
    let (mut app_server, _requests, proxy) = start_recording_app_server(
        &app.config,
        /*blocked_thread_list*/ None,
        /*failed_thread_name*/ None,
    )
    .await?;
    let started = app_server
        .resume_thread(
            &app.local_settings,
            app.config.clone(),
            thread_id,
            crate::app_server_session::ResumeModelSettings::RestoreFromThread,
        )
        .await?;
    let initial_cells = crate::thread_transcript::thread_items_to_transcript_cells(
        Some(thread_id),
        &app.config.cwd,
        started.turns.iter().flat_map(Turn::item_payloads).cloned(),
        crate::thread_transcript::RawReasoningVisibility::Hidden,
        Some(&app.config),
    );
    app.bind_test_backend(app_server.backend_id());
    app.enqueue_primary_thread_session(started.session, started.turns)
        .await?;
    app.transcript_cells = initial_cells;
    assert_eq!(
        app.transcript_cells
            .iter()
            .filter_map(|cell| cell.as_any().downcast_ref::<UserHistoryCell>())
            .map(|user| user.message.as_str())
            .collect::<Vec<_>>(),
        vec!["hidden cross-page review prompt", "newer visible prompt"]
    );
    app.backtrack.overlay_preview_active = true;
    app.backtrack.nth_user_message = 1;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    app.open_transcript_overlay(&mut tui);
    app.apply_backtrack_selection_internal(app.backtrack.nth_user_message);
    let cursor = app_server
        .begin_older_history_page(thread_id)
        .expect("review-mode marker should remain on an older page");
    let request_id = app_server.next_request_id();
    let page: ThreadItemsListResponse = app_server
        .request_handle()
        .request_typed(ClientRequest::ThreadItemsList {
            request_id,
            params: ThreadItemsListParams {
                thread_id: thread_id.to_string(),
                defer_images: false,
                turn_id: None,
                cursor: Some(ThreadItemsListCursor::Opaque(cursor.clone())),
                limit: Some(crate::app_server_session::HISTORY_ITEM_PAGE_LIMIT),
                sort_direction: Some(SortDirection::Desc),
                defer_output: None,
            },
        })
        .await?;
    app.handle_older_history_page(&mut tui, &mut app_server, thread_id, &cursor, Ok(page))
        .await?;

    let visible_user_messages = app
        .transcript_cells
        .iter()
        .filter_map(|cell| cell.as_any().downcast_ref::<UserHistoryCell>())
        .map(|user| user.message.clone())
        .collect::<Vec<_>>();
    assert_eq!(
        visible_user_messages,
        vec!["older visible prompt", "newer visible prompt"]
    );
    assert_eq!(app.backtrack.nth_user_message, 1);
    let area = ratatui::layout::Rect::new(
        /*x*/ 0, /*y*/ 0, /*width*/ 80, /*height*/ 12,
    );
    let mut buffer = Buffer::empty(area);
    let Some(Overlay::Transcript(overlay)) = app.overlay.as_mut() else {
        panic!("expected a transcript overlay");
    };
    overlay.render(area, &mut buffer);
    let highlighted_output = area
        .positions()
        .filter(|position| {
            buffer[*position]
                .style()
                .add_modifier
                .contains(ratatui::style::Modifier::REVERSED)
        })
        .map(|position| buffer[position].symbol())
        .collect::<String>();
    let highlighted_message = visible_user_messages
        .iter()
        .find(|message| highlighted_output.contains(message.as_str()))
        .expect("the selected user message should remain highlighted");
    insta::assert_snapshot!(
        format!(
            "{}\nhighlighted: {highlighted_message}",
            visible_user_messages.join("\n")
        ),
        @r"
    older visible prompt
    newer visible prompt
    highlighted: newer visible prompt
    ");

    app_server.shutdown().await?;
    proxy.await??;
    Ok(())
}

#[tokio::test]
async fn transcript_alt_beginning_loads_every_older_history_page() -> Result<()> {
    let (mut app, mut app_event_rx, _op_rx) = make_test_app_with_channels().await;
    let codex_home = tempdir()?;
    app.config.codex_home = codex_home.path().to_path_buf().abs();
    app.config.sqlite = SqliteConfig::new_for_testing(codex_home.path().abs());
    app.local_settings.tui.terminal_resize_reflow_max_rows = Some(2);
    let thread_id = create_fake_paginated_rollout(
        codex_home.path(),
        "2026-01-02T00-00-00",
        "2026-01-02T00:00:00Z",
        "multi-page transcript",
        Some(app.config.model_provider_id.as_str()),
        /*git_info*/ None,
    )
    .map_err(|error| color_eyre::eyre::eyre!("failed to create paginated rollout: {error}"))?;
    let thread_id = ThreadId::from_string(&thread_id)?;
    let path = rollout_path(
        codex_home.path(),
        "2026-01-02T00-00-00",
        &thread_id.to_string(),
    );
    let mut records = std::fs::read_to_string(&path)?
        .lines()
        .map(serde_json::from_str::<serde_json::Value>)
        .collect::<Result<Vec<_>, _>>()?;
    let events = std::iter::once(EventMsg::TurnStarted(TurnStartedEvent {
        turn_attribution: None,
        turn_id: "multi-page-turn".to_string(),
        client_turn_id: None,
        root_turn_id: None,
        trace_id: None,
        started_at: None,
        model_context_window: None,
        collaboration_mode_kind: Default::default(),
    }))
    .chain((0..305).map(|index| {
        EventMsg::ItemCompleted(ItemCompletedEvent {
            content_token_count: None,
            thread_id,
            turn_id: "multi-page-turn".to_string(),
            item: TurnItem::AgentMessage(AgentMessageItem {
                file_environment: None,
                moderation: None,
                id: format!("history-item-{index}"),
                content: vec![AgentMessageContent::Text {
                    text: format!("history output {index}"),
                }],
                phase: None,
                memory_citation: None,
                delivery: None,
                questions: None,
                content_format: None,
                rendering: None,
            }),
            started_at_ms: None,
            completed_at_ms: 0,
        })
    }));
    for event in events {
        records.push(serde_json::json!({
            "timestamp": "2026-01-02T00:00:00Z",
            "ordinal": records.len(),
            "type": "event_msg",
            "payload": serde_json::to_value(event)?,
        }));
    }
    let records = records
        .into_iter()
        .map(|record| record.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(path, format!("{records}\n"))?;

    let (mut app_server, requests, proxy) = start_recording_app_server(
        &app.config,
        /*blocked_thread_list*/ None,
        /*failed_thread_name*/ None,
    )
    .await?;
    let started = app_server
        .resume_thread(
            &app.local_settings,
            app.config.clone(),
            thread_id,
            crate::app_server_session::ResumeModelSettings::RestoreFromThread,
        )
        .await?;
    let initial_cells = crate::thread_transcript::thread_items_to_transcript_cells(
        Some(thread_id),
        &app.config.cwd,
        started.turns.iter().flat_map(Turn::item_payloads).cloned(),
        crate::thread_transcript::RawReasoningVisibility::Hidden,
        Some(&app.config),
    );
    app.bind_test_backend(app_server.backend_id());
    app.enqueue_primary_thread_session(started.session, started.turns)
        .await?;
    app.transcript_cells = initial_cells;
    while app_event_rx.try_recv().is_ok() {}
    let initial_turn_requests = recorded_params(&requests, "thread/turns/list").len();
    let initial_item_requests = recorded_params(&requests, "thread/items/list").len();
    let export_path = codex_home.path().join("complete-export.md");
    app.chat_widget
        .set_queue_autosend_suppressed(/*suppressed*/ true);
    app.chat_widget.insert_str("queued after export");
    app.chat_widget
        .handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    let mut tui = crate::tui::test_support::make_test_tui()?;
    // Keep the large dispatcher future off the Windows test thread's stack.
    Box::pin(app.handle_event(
        &mut tui,
        &mut app_server,
        AppEvent::ExportTranscript {
            destination: TranscriptExportDestination::File(export_path.clone()),
            loaded_only: false,
        },
    ))
    .await?;
    assert!(app.chat_widget.queued_user_message_texts().is_empty());
    let markdown = std::fs::read_to_string(export_path)?;
    assert!(
        (0..305)
            .map(|index| format!("history output {index}"))
            .eq(markdown.lines().filter(|line| line.starts_with("history")))
    );
    assert!(
        recorded_params(&requests, "thread/turns/list")[initial_turn_requests..]
            .iter()
            .all(|params| params["itemsView"] == "notLoaded")
    );
    assert!(
        recorded_params(&requests, "thread/items/list")[initial_item_requests..]
            .iter()
            .all(|params| {
                params["limit"] == crate::app_server_session::HISTORY_ITEM_PAGE_LIMIT
            })
    );
    app.scrollback_has_older_history = app_server.has_older_history(thread_id);
    assert!(app.scrollback_has_older_history);
    while app_event_rx.try_recv().is_ok() {}
    let initial_page_requests = recorded_params(&requests, "thread/items/list").len();
    app.open_transcript_overlay(&mut tui);

    app.handle_backtrack_overlay_event(
        &mut tui,
        &mut app_server,
        TuiEvent::Key(KeyEvent::new(KeyCode::Char('<'), KeyModifiers::ALT)),
    )?;
    while app_server.has_older_history(thread_id) {
        let event = tokio::time::timeout(Duration::from_secs(5), app_event_rx.recv())
            .await?
            .ok_or_else(|| color_eyre::eyre::eyre!("history event channel closed"))?;
        if matches!(event, AppEvent::OlderThreadHistoryLoaded { .. }) {
            Box::pin(app.handle_event(&mut tui, &mut app_server, event)).await?;
        }
    }

    assert!(recorded_params(&requests, "thread/items/list").len() >= initial_page_requests + 3);
    assert!(app.transcript_cells.iter().any(|cell| {
        cell.display_lines(/*width*/ 80)
            .iter()
            .any(|line| line.to_string().contains("history output 0"))
    }));
    let Some(Overlay::Transcript(overlay)) = app.overlay.as_mut() else {
        panic!("expected transcript overlay after beginning navigation");
    };
    let area = Rect::new(
        /*x*/ 0, /*y*/ 0, /*width*/ 80, /*height*/ 12,
    );
    let mut buffer = Buffer::empty(area);
    overlay.render(area, &mut buffer);
    let visible = (area.y..area.bottom())
        .map(|y| {
            (area.x..area.right())
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(visible.contains("history output 0"), "{visible}");
    assert!(!visible.contains("history output 304"), "{visible}");
    app_server.shutdown().await?;
    proxy.await??;
    Ok(())
}

#[tokio::test]
async fn remote_legacy_history_start_negotiates_once_for_resume_and_fork() -> Result<()> {
    let (app, _codex_home) = make_history_test_app().await?;
    let legacy_thread_id =
        create_history_rollout(&app.config, ThreadHistoryMode::Legacy, "legacy history")?;
    let paginated_thread_id = create_history_rollout(
        &app.config,
        ThreadHistoryMode::Paginated,
        "paginated history",
    )?;
    let (mut app_server, requests, proxy) = start_recording_app_server_with_history(
        &app.config,
        HistoryCapabilities::LegacyOnly,
        /*blocked_thread_list*/ None,
        /*failed_thread_name*/ None,
        crate::app_server_session::ThreadParamsMode::Embedded,
        LoaderOverrides::default(),
    )
    .await?;

    let started = app_server.start_thread(&app.config).await?;
    let resumed = app_server
        .resume_thread(
            &app.local_settings,
            app.config.clone(),
            legacy_thread_id,
            crate::app_server_session::ResumeModelSettings::RestoreFromThread,
        )
        .await?;
    let forked = app_server
        .fork_thread(&app.local_settings, app.config.clone(), legacy_thread_id)
        .await?;

    assert_ne!(started.session.thread_id, legacy_thread_id);
    assert_eq!(resumed.session.thread_id, legacy_thread_id);
    assert_ne!(forked.session.thread_id, legacy_thread_id);
    let starts = recorded_params(&requests, "thread/start");
    assert_eq!(starts.len(), 2);
    assert_eq!(starts[0]["historyMode"], "paginated");
    assert_eq!(starts[1]["historyMode"], serde_json::Value::Null);

    for method in ["thread/resume", "thread/fork"] {
        let params = recorded_params(&requests, method);
        assert_eq!(params.len(), 1, "legacy {method} must not be reprobed");
        assert_ne!(params[0]["excludeTurns"], true);
    }
    assert!(recorded_params(&requests, "thread/turns/list").is_empty());
    assert!(recorded_params(&requests, "thread/items/list").is_empty());

    let initial_read_count = recorded_params(&requests, "thread/read").len();
    let exported = crate::app::transcript_export::load_export_transcript(
        &mut app_server,
        paginated_thread_id,
        crate::thread_transcript::RawReasoningVisibility::Hidden,
        Some(&app.config),
        vec![Arc::new(PlainHistoryCell::new(vec!["visible".into()]))],
    )
    .await
    .map_err(|error| color_eyre::eyre::eyre!(error))?;
    assert_eq!(exported[0].raw_lines()[0].to_string(), "visible");
    assert!(
        recorded_params(&requests, "thread/read")[initial_read_count..]
            .iter()
            .any(|params| params["includeTurns"] == true)
    );
    assert_eq!(recorded_params(&requests, "thread/turns/list").len(), 1);

    let (_status_sender, status_updates) = tokio::sync::broadcast::channel(/*capacity*/ 1);
    let response = crate::dynamic_tools::execute(
        app_server.request_handle(),
        codex_app_server_protocol::DynamicToolCallParams {
            supported_result_format: None,
            thread_id: started.session.thread_id.to_string(),
            turn_id: "source-turn".to_string(),
            call_id: "legacy-wait".to_string(),
            namespace: Some(crate::dynamic_tools::NAMESPACE.to_string()),
            tool: "wait_threads".to_string(),
            arguments: serde_json::json!({
                "targets": [{"threadId": legacy_thread_id}],
                "timeoutMs": 0
            }),
        },
        codex_app_server_protocol::ThreadStartParams::default(),
        app.config.features.get().clone(),
        status_updates,
        /*origin*/ None,
    )
    .await;
    assert!(response.success, "{response:?}");
    assert!(
        recorded_params(&requests, "thread/read")
            .iter()
            .any(|params| {
                params["threadId"] == legacy_thread_id.to_string() && params["includeTurns"] == true
            })
    );

    app_server.shutdown().await?;
    proxy.await??;
    Ok(())
}

#[tokio::test]
async fn remote_legacy_history_start_retries_unsupported_paginated_variant() -> Result<()> {
    let (app, _codex_home) = make_history_test_app().await?;
    let (mut app_server, requests, proxy) = start_recording_app_server_with_history(
        &app.config,
        HistoryCapabilities::LegacyOnlyUnsupportedVariant,
        /*blocked_thread_list*/ None,
        /*failed_thread_name*/ None,
        crate::app_server_session::ThreadParamsMode::Embedded,
        LoaderOverrides::default(),
    )
    .await?;

    app_server.start_thread(&app.config).await?;

    let starts = recorded_params(&requests, "thread/start");
    assert_eq!(starts.len(), 2);
    assert_eq!(starts[0]["historyMode"], "paginated");
    assert_eq!(starts[1]["historyMode"], serde_json::Value::Null);

    app_server.shutdown().await?;
    proxy.await??;
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LegacyHistoryRequest {
    Resume,
    Fork,
}

async fn assert_remote_legacy_history_retry(request: LegacyHistoryRequest) -> Result<()> {
    let (app, _codex_home) = make_history_test_app().await?;
    let legacy_thread_id =
        create_history_rollout(&app.config, ThreadHistoryMode::Legacy, "legacy history")?;
    let (mut app_server, requests, proxy) = start_recording_app_server_with_history(
        &app.config,
        HistoryCapabilities::LegacyOnly,
        /*blocked_thread_list*/ None,
        /*failed_thread_name*/ None,
        crate::app_server_session::ThreadParamsMode::Embedded,
        LoaderOverrides::default(),
    )
    .await?;

    let method = match request {
        LegacyHistoryRequest::Resume => {
            let resumed = app_server
                .resume_thread(
                    &app.local_settings,
                    app.config.clone(),
                    legacy_thread_id,
                    crate::app_server_session::ResumeModelSettings::RestoreFromThread,
                )
                .await?;
            assert_eq!(resumed.session.thread_id, legacy_thread_id);
            "thread/resume"
        }
        LegacyHistoryRequest::Fork => {
            let forked = app_server
                .fork_thread(&app.local_settings, app.config.clone(), legacy_thread_id)
                .await?;
            assert_ne!(forked.session.thread_id, legacy_thread_id);
            "thread/fork"
        }
    };
    let attempts = recorded_params(&requests, method);
    if request == LegacyHistoryRequest::Resume {
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[0]["excludeTurns"], true);
    } else {
        assert_eq!(attempts.len(), 1);
    }
    assert_ne!(
        attempts.last().expect("history request")["excludeTurns"],
        true
    );
    assert!(recorded_params(&requests, "thread/turns/list").is_empty());
    assert!(recorded_params(&requests, "thread/items/list").is_empty());

    app_server.shutdown().await?;
    proxy.await??;
    Ok(())
}

#[tokio::test]
async fn remote_legacy_history_resume_retries_generic_method_not_found() -> Result<()> {
    Box::pin(assert_remote_legacy_history_retry(
        LegacyHistoryRequest::Resume,
    ))
    .await
}

#[tokio::test]
async fn remote_legacy_history_fork_avoids_unsupported_fields() -> Result<()> {
    assert_remote_legacy_history_retry(LegacyHistoryRequest::Fork).await
}

#[tokio::test]
async fn paginated_fork_survives_post_response_hydration_failure() -> Result<()> {
    let (app, _codex_home) = Box::pin(make_history_test_app()).await?;
    let parent_thread_id = create_history_rollout(
        &app.config,
        ThreadHistoryMode::Paginated,
        "paginated fork parent",
    )?;
    let (mut app_server, requests, proxy) = start_recording_app_server_with_history(
        &app.config,
        HistoryCapabilities::ForkHydrationFails,
        /*blocked_thread_list*/ None,
        /*failed_thread_name*/ None,
        crate::app_server_session::ThreadParamsMode::Embedded,
        LoaderOverrides::default(),
    )
    .await?;

    let started = Box::pin(app_server.resume_thread(
        &app.local_settings,
        app.config.clone(),
        parent_thread_id,
        crate::app_server_session::ResumeModelSettings::RestoreFromThread,
    ))
    .await?;
    assert_eq!(started.session.thread_id, parent_thread_id);

    let forked =
        Box::pin(app_server.fork_thread(&app.local_settings, app.config.clone(), parent_thread_id))
            .await?;

    assert_ne!(forked.session.thread_id, parent_thread_id);
    assert_eq!(recorded_params(&requests, "thread/fork").len(), 1);

    app_server.shutdown().await?;
    proxy.await??;
    Ok(())
}

#[tokio::test]
async fn underfilled_scrollback_fetches_older_pages_without_opening_the_transcript() -> Result<()> {
    let (mut app, mut app_event_rx, _op_rx) = make_test_app_with_channels().await;
    let codex_home = tempdir()?;
    app.config.codex_home = codex_home.path().to_path_buf().abs();
    app.config.sqlite = SqliteConfig::new_for_testing(codex_home.path().abs());
    // Keep initial hydration within the inline scrollback budget so refill has work to do.
    app.local_settings.transcript_mode = crate::transcript_mode::TranscriptMode::Terminal;
    app.local_settings.tui.alternate_screen = codex_config::types::AltScreenMode::Never;
    app.local_settings.tui.terminal_resize_reflow_max_rows = Some(8);
    let thread_id = create_history_rollout(
        &app.config,
        ThreadHistoryMode::Paginated,
        "scrollback pagination",
    )?;
    let path = rollout_path(
        codex_home.path(),
        "2026-01-02T00-00-00",
        &thread_id.to_string(),
    );
    let mut records = std::fs::read_to_string(&path)?
        .lines()
        .map(serde_json::from_str::<serde_json::Value>)
        .collect::<Result<Vec<_>, _>>()?;
    let events = std::iter::once(EventMsg::TurnStarted(TurnStartedEvent {
        turn_attribution: None,
        turn_id: "scrollback-pagination-turn".to_string(),
        client_turn_id: None,
        root_turn_id: None,
        trace_id: None,
        started_at: None,
        model_context_window: None,
        collaboration_mode_kind: Default::default(),
    }))
    .chain((0..420).map(|index| {
        EventMsg::ItemCompleted(ItemCompletedEvent {
            content_token_count: None,
            thread_id,
            turn_id: "scrollback-pagination-turn".to_string(),
            item: TurnItem::AgentMessage(AgentMessageItem {
                file_environment: None,
                moderation: None,
                id: format!("scrollback-item-{index}"),
                content: vec![AgentMessageContent::Text {
                    text: format!("scrollback output {index}"),
                }],
                phase: None,
                memory_citation: None,
                delivery: None,
                questions: None,
                content_format: None,
                rendering: None,
            }),
            started_at_ms: None,
            completed_at_ms: 0,
        })
    }));
    for event in events {
        records.push(serde_json::json!({
            "timestamp": "2026-01-02T00:00:00Z",
            "ordinal": records.len(),
            "type": "event_msg",
            "payload": serde_json::to_value(event)?,
        }));
    }
    let records = records
        .into_iter()
        .map(|record| record.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(path, format!("{records}\n"))?;

    let (mut app_server, requests, proxy) = start_recording_app_server(
        &app.config,
        /*blocked_thread_list*/ None,
        /*failed_thread_name*/ None,
    )
    .await?;
    let started = app_server
        .resume_thread(
            &app.local_settings,
            app.config.clone(),
            thread_id,
            crate::app_server_session::ResumeModelSettings::RestoreFromThread,
        )
        .await?;
    let mut initial_cells = crate::thread_transcript::thread_items_to_transcript_cells(
        Some(thread_id),
        &app.config.cwd,
        started.turns.iter().flat_map(Turn::item_payloads).cloned(),
        crate::thread_transcript::RawReasoningVisibility::Hidden,
        Some(&app.config),
    );
    initial_cells.insert(
        /*index*/ 0,
        Arc::new(crate::history_cell::new_session_info(
            &app.config,
            &app.local_settings,
            started.session.model.as_str(),
            started.session.model.as_str(),
            &started.session,
            /*is_first_event*/ false,
            Some("This is a test announcement".to_string()),
            /*auth_plan*/ None,
        )),
    );
    app.bind_test_backend(app_server.backend_id());
    app.enqueue_primary_thread_session(started.session, started.turns)
        .await?;
    app.transcript_cells = initial_cells;
    app.scrollback_has_older_history = app_server.has_older_history(thread_id);
    app.local_settings.tui.terminal_resize_reflow_max_rows = Some(650);
    let initial_cell_count = app.transcript_cells.len();
    let initial_page_requests = recorded_params(&requests, "thread/items/list").len();
    let mut tui = crate::tui::test_support::make_test_tui()?;

    app.scrollback_has_older_history = false;
    app.handle_key_event(
        &mut tui,
        &mut app_server,
        KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL),
    )
    .await;
    assert!(app.scrollback_has_older_history);
    if let Some(Overlay::Transcript(overlay)) = app.overlay.as_mut() {
        let area = Rect::new(
            /*x*/ 0, /*y*/ 0, /*width*/ 100, /*height*/ 16,
        );
        let render_overlay = |overlay: &mut crate::pager_overlay::TranscriptOverlay| {
            let mut buffer = Buffer::empty(area);
            overlay.render(area, &mut buffer);
            (area.y..area.bottom())
                .map(|y| {
                    (area.x..area.right())
                        .map(|x| buffer[(x, y)].symbol())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        // Inspect the loaded start without Home, which now requests all older pages.
        render_overlay(overlay);
        overlay.set_highlight_cell(Some(0));
        let partial = render_overlay(overlay);
        assert!(partial.contains("Earlier messages available."));
        assert!(!partial.contains("OpenAI Codex"));
        assert!(!partial.contains("This is a test announcement"));
        assert!(!partial.contains('%'));

        overlay.handle_event(
            &mut tui,
            TuiEvent::Key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE)),
        )?;
        let loading = render_overlay(overlay);
        assert!(loading.contains("Loading earlier messages…"));
        assert!(!loading.contains("OpenAI Codex"));
        assert!(!loading.contains('%'));
    } else {
        panic!("expected transcript overlay");
    }
    app.close_transcript_overlay(&mut tui);

    let terminal_width = tui.terminal.last_known_screen_size.into();
    app.reflow_transcript_now(&mut tui, terminal_width)?;
    let request = loop {
        match app_event_rx.recv().await {
            Some(event @ AppEvent::RequestOlderScrollbackHistory { .. }) => break event,
            Some(_) => {}
            None => panic!("scrollback refill request channel closed"),
        }
    };
    // Page workers need to reach their owner after a different connection rotates the UI channel.
    app.backend_event_generations
        .insert(app_server.backend_id(), uuid::Uuid::new_v4());
    let (_sender, mut rotated) = tokio::sync::mpsc::unbounded_channel();
    let mut next_page = async |app: &mut App| -> Result<AppEvent> {
        let completion = tokio::time::timeout(
            Duration::from_secs(10),
            app.saved_openings.next_event(&mut rotated),
        )
        .await?
        .unwrap();
        Ok(app.accept_backend_completion(completion).unwrap())
    };
    Box::pin(app.handle_event(&mut tui, &mut app_server, request)).await?;
    // Fail the second page, retry it, then hold the next response past the replay deadline.
    let size = tui.terminal.last_known_screen_size;
    for attempt in 1..=5 {
        let mut loaded = next_page(&mut app).await?;
        if attempt == 2
            && let AppEvent::OlderThreadHistoryLoaded { result, .. } = &mut loaded
        {
            *result = Err("page unavailable".to_string());
        }
        Box::pin(app.handle_event(&mut tui, &mut app_server, loaded)).await?;
        assert_eq!(
            app.transcript_reflow.has_pending_reflow(),
            matches!(attempt, 2 | 5),
            "after page request {attempt}"
        );
        if attempt == 3 {
            *app.transcript_reflow
                .refill_deadline
                .as_mut()
                .expect("buffered page") = Instant::now();
        }
        if matches!(attempt, 2 | 3) {
            app.maybe_run_resize_reflow(&mut tui, size)?;
            let oldest = tui
                .pending_history_lines_for_test()
                .into_iter()
                .map(|row| row.line.to_string())
                .find(|line| line.contains("scrollback output"))
                .expect("queued history");
            if attempt == 2 {
                insta::assert_snapshot!(oldest, @"• scrollback output 312");
                while let Ok(event) = app_event_rx.try_recv() {
                    assert!(!matches!(
                        event,
                        AppEvent::RequestOlderScrollbackHistory { .. }
                    ));
                }
                assert!(app.request_older_history_page(&mut app_server, thread_id));
            } else {
                insta::assert_snapshot!(oldest, @"• scrollback output 212");
                assert!(app_server.pending_older_history_cursor(thread_id).is_some());
            }
        }
    }

    assert!(app.overlay.is_none());
    assert_eq!(app.transcript_cells.len(), initial_cell_count + 400);
    assert_eq!(
        recorded_params(&requests, "thread/items/list").len(),
        initial_page_requests + 5
    );
    app.maybe_run_resize_reflow(&mut tui, size)?;
    let queued = tui.pending_history_lines_for_test();
    assert_eq!(queued.len(), 650);
    let oldest_rows = queued[..4]
        .iter()
        .map(|row| row.line.to_string())
        .collect::<Vec<_>>();
    insta::assert_snapshot!(oldest_rows.join("\n"), @"
    Earlier messages are available — press ⌃t to view the full transcript
    • scrollback output 95

    • scrollback output 96
    ");

    // Deliver the final page between the native transcript reset and its queued replay.
    app.config.features.disable(Feature::TuiWorkspace)?;
    let cursor = app_server.older_item_cursor(thread_id).unwrap().to_string();
    assert!(app.request_older_history_page(&mut app_server, thread_id));
    let snapshot = app.threads.thread_event_channels[&thread_id]
        .store
        .lock()
        .await
        .snapshot();
    app.render_thread_snapshot(
        &mut tui,
        &mut app_server,
        thread_id,
        snapshot,
        /*resume_restored_queue*/ false,
    )
    .await?;
    loop {
        let event = app_event_rx.try_recv()?;
        let reset = matches!(event, AppEvent::ResetTranscriptForThreadSwitch);
        Box::pin(app.handle_event(&mut tui, &mut app_server, event)).await?;
        if reset {
            break;
        }
    }
    let reply = next_page(&mut app).await?;
    Box::pin(app.handle_event(&mut tui, &mut app_server, reply)).await?;
    assert_eq!(
        app_server.older_item_cursor(thread_id),
        Some(cursor.as_str())
    );
    drain_app_events(&mut app, &mut tui, &mut app_server, &mut app_event_rx).await?;
    let reply = next_page(&mut app).await?;
    Box::pin(app.handle_event(&mut tui, &mut app_server, reply)).await?;
    assert!(
        app.transcript_cells
            .iter()
            .flat_map(|cell| cell.raw_lines())
            .any(|line| line.to_string().contains("scrollback output 0"))
    );

    app_server.shutdown().await?;
    proxy.await??;
    Ok(())
}

#[tokio::test]
async fn paginated_workflows_never_request_full_thread_history() -> Result<()> {
    let (app, _codex_home) = make_history_test_app().await?;
    let paginated_thread_id = create_history_rollout(
        &app.config,
        ThreadHistoryMode::Paginated,
        "paginated visible history",
    )?;
    let legacy_thread_id = create_history_rollout(
        &app.config,
        ThreadHistoryMode::Legacy,
        "legacy visible history",
    )?;
    let (mut app_server, requests, proxy) = start_recording_app_server(
        &app.config,
        /*blocked_thread_list*/ None,
        /*failed_thread_name*/ None,
    )
    .await?;

    app_server.remember_thread_history_mode(paginated_thread_id, ThreadHistoryMode::Legacy);
    let resumed = Box::pin(app_server.resume_thread(
        &app.local_settings,
        app.config.clone(),
        paginated_thread_id,
        crate::app_server_session::ResumeModelSettings::RestoreFromThread,
    ))
    .await?;
    assert_eq!(resumed.session.thread_id, paginated_thread_id);
    assert_eq!(recorded_params(&requests, "thread/read").len(), 1);
    let resume_requests = recorded_params(&requests, "thread/resume");
    assert_eq!(resume_requests.len(), 1);
    assert_eq!(resume_requests[0]["excludeTurns"], true);
    let cells = crate::thread_transcript::load_session_transcript(
        &mut app_server,
        paginated_thread_id,
        crate::thread_transcript::RawReasoningVisibility::Hidden,
        Some(&app.config),
    )
    .await?;
    assert!(!cells.is_empty());
    Box::pin(app_server.fork_thread(&app.local_settings, app.config.clone(), paginated_thread_id))
        .await?;
    let mut side_config = app.config.clone();
    side_config.ephemeral = true;
    Box::pin(app_server.fork_side_thread(
        &crate::test_support::client_settings(&side_config),
        side_config,
        /*parent_permissions*/ None,
        paginated_thread_id,
        /*selected_profile*/ None,
        crate::app_server_session::SideChatStorage::Temporary,
    ))
    .await?;

    let paginated_reads = recorded_params(&requests, "thread/read");
    assert!(!paginated_reads.is_empty());
    assert!(
        paginated_reads
            .iter()
            .all(|params| params["includeTurns"] != true),
        "paginated workflows requested full history: {paginated_reads:?}"
    );
    assert!(!recorded_params(&requests, "thread/turns/list").is_empty());
    assert!(!recorded_params(&requests, "thread/items/list").is_empty());

    let previous_read_count = paginated_reads.len();
    let preview = crate::resume_picker::load_transcript_preview(
        &mut app_server,
        legacy_thread_id,
        Some(&app.config),
    )
    .await?;
    assert!(!preview.is_empty());
    let preview_reads = recorded_params(&requests, "thread/read");
    let preview_include_turns = preview_reads[previous_read_count..]
        .iter()
        .map(|params| params["includeTurns"].as_bool().unwrap_or(false))
        .collect::<Vec<_>>();
    assert_eq!(preview_include_turns, vec![false]);

    let previous_read_count = preview_reads.len();
    crate::thread_transcript::load_session_transcript(
        &mut app_server,
        legacy_thread_id,
        crate::thread_transcript::RawReasoningVisibility::Hidden,
        Some(&app.config),
    )
    .await?;
    let legacy_reads = recorded_params(&requests, "thread/read");
    let legacy_include_turns = legacy_reads[previous_read_count..]
        .iter()
        .map(|params| params["includeTurns"].as_bool().unwrap_or(false))
        .collect::<Vec<_>>();
    assert_eq!(legacy_include_turns, vec![false, true]);

    app_server.shutdown().await?;
    proxy.await??;
    Ok(())
}

#[tokio::test]
async fn agents_overview_stop_uses_history_mode_for_turn_lookup() -> Result<()> {
    let (mut app, _codex_home) = make_history_test_app().await?;
    let paginated_thread_id = create_history_rollout(
        &app.config,
        ThreadHistoryMode::Paginated,
        "paginated background task",
    )?;
    let cases = [
        (paginated_thread_id, vec![false], 1),
        (
            create_history_rollout(
                &app.config,
                ThreadHistoryMode::Legacy,
                "legacy background task",
            )?,
            vec![false, true],
            0,
        ),
    ];
    let (mut app_server, requests, proxy) = start_recording_app_server_with_history(
        &app.config,
        HistoryCapabilities::Current,
        /*blocked_thread_list*/ None,
        /*failed_thread_name*/ None,
        crate::app_server_session::ThreadParamsMode::Embedded,
        LoaderOverrides::default(),
    )
    .await?;

    for (thread_id, expected_include_turns, expected_turn_page_count) in cases {
        let previous_reads = recorded_params(&requests, "thread/read");
        let previous_turn_page_count = recorded_params(&requests, "thread/turns/list").len();

        app.stop_agents_overview_thread(&mut app_server, thread_id)
            .await;

        let reads = recorded_params(&requests, "thread/read");
        let include_turns = reads[previous_reads.len()..]
            .iter()
            .map(|params| params["includeTurns"].as_bool().unwrap_or(false))
            .collect::<Vec<_>>();
        assert_eq!(include_turns, expected_include_turns);
        assert_eq!(
            recorded_params(&requests, "thread/turns/list").len() - previous_turn_page_count,
            expected_turn_page_count
        );
    }

    app_server.shutdown().await?;
    proxy.await??;
    Ok(())
}

#[tokio::test]
async fn agents_overview_seeds_loaded_threads_when_recent_listing_is_unavailable() -> Result<()> {
    for (capabilities, expected_sort_keys) in [
        (
            HistoryCapabilities::LegacyOnly,
            vec!["recency_at", "recency_at", "updated_at", "updated_at"],
        ),
        (
            HistoryCapabilities::FirstOverviewReadFails,
            vec!["recency_at", "recency_at"],
        ),
        (
            HistoryCapabilities::ThreadListFails,
            vec!["recency_at", "recency_at", "recency_at"],
        ),
    ] {
        let (mut app, _codex_home) = make_history_test_app().await?;
        let (mut app_server, requests, proxy) = start_recording_app_server_with_history(
            &app.config,
            capabilities,
            /*blocked_thread_list*/ None,
            /*failed_thread_name*/ None,
            crate::app_server_session::ThreadParamsMode::Embedded,
            LoaderOverrides::default(),
        )
        .await?;
        if capabilities == HistoryCapabilities::ThreadListFails {
            // Saved turns alone do not establish a task during discovery.
            for mode in [ThreadHistoryMode::Legacy, ThreadHistoryMode::Paginated] {
                let hidden = create_history_rollout(&app.config, mode, /*preview*/ "")?;
                let model = app.resume_model_settings(&app.config);
                app_server
                    .resume_thread(&app.local_settings, app.config.clone(), hidden, model)
                    .await?;
            }
        }
        let fail_read = capabilities == HistoryCapabilities::FirstOverviewReadFails;
        let id = if fail_read {
            // A name makes this editor a task, even without a preview in recent history.
            let id = app_server
                .start_thread(&app.config)
                .await?
                .session
                .thread_id;
            app_server.thread_set_name(id, "Named task".into()).await?;
            id
        } else {
            let id = create_history_rollout(&app.config, ThreadHistoryMode::Legacy, "Saved task")?;
            let model = app.resume_model_settings(&app.config);
            app_server
                .resume_thread(&app.local_settings, app.config.clone(), id, model)
                .await?;
            id
        };
        app.app_server_target = AppServerTarget::LocalDaemon {
            allow_embedded_fallback: true,
            endpoint: crate::RemoteAppServerEndpoint::UnixSocket {
                socket_path: test_path_buf("/tmp/unused.sock").abs(),
            },
        };
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.app_event_tx = AppEventSender::new(tx);
        for attempt in 0..2 {
            if attempt == 0 && !fail_read {
                app.refresh_agents_overview_threads(&app_server);
            } else if attempt == 1 && fail_read {
                // A failed read must retry without a notification or reopening the overview.
                assert!(app.agents_overview.active_refresh.is_some());
            } else {
                app.open_agents_overview(&app_server);
            }
            let Some(AppEvent::AgentsOverviewThreadsLoaded { request_id, result }) =
                tokio::time::timeout(Duration::from_secs(10), rx.recv()).await?
            else {
                panic!("expected overview result")
            };
            app.apply_agents_overview_thread_refresh(&app_server, request_id, result);
            if fail_read && attempt == 0 {
                assert!(app.threads.overview.threads.is_empty());
                continue;
            }
            assert_eq!(
                app.threads
                    .overview
                    .threads
                    .keys()
                    .copied()
                    .collect::<Vec<_>>(),
                vec![id]
            );
            let initial_list_failed =
                attempt == 0 && capabilities == HistoryCapabilities::ThreadListFails;
            assert_eq!(
                app.agents_overview
                    .initialized
                    .contains(&app_server.backend_id()),
                !initial_list_failed
            );
            assert_eq!(
                app.agents_overview.has_more(&app.backend_registry),
                initial_list_failed
            );
            if attempt == 0 {
                app.handle_app_server_event(
                    &app_server,
                    AppServerEvent::ServerNotification(Box::new(
                        ServerNotification::ThreadStatusChanged(
                            codex_app_server_protocol::ThreadStatusChangedNotification {
                                thread_id: id.to_string(),
                                status: codex_app_server_protocol::ThreadStatus::Idle,
                            },
                        ),
                    )),
                )
                .await;
                assert!(app.agents_overview.active_refresh.is_none());
            }
        }
        if capabilities == HistoryCapabilities::ThreadListFails {
            let rows = &app.threads.overview.threads;
            let titles = app
                .agents_overview
                .visible_thread_ids
                .iter()
                .map(|id| rows[id].as_ref().unwrap().preview.as_str())
                .collect::<Vec<_>>();
            insta::assert_snapshot!(format!("{titles:?}"), @r#"["Saved task"]"#);
        }
        if fail_read {
            assert_eq!(recorded_params(&requests, "thread/loaded/list").len(), 1);
            assert_eq!(app.agents_overview.visible_thread_ids, [id]);
            assert_eq!(recorded_params(&requests, "thread/read").len(), 2);
        }
        let list_requests = recorded_params(&requests, "thread/list");
        let mut sort_keys = list_requests
            .iter()
            .map(|params| params["sortKey"].as_str().unwrap())
            .filter(|sort_key| *sort_key != "section_position")
            .collect::<Vec<_>>();
        sort_keys.sort_unstable();
        assert_eq!(sort_keys, expected_sort_keys);
        app_server.shutdown().await?;
        proxy.await??;
    }
    Ok(())
}

#[tokio::test]
async fn agents_overview_stop_uses_full_history_after_legacy_negotiation() -> Result<()> {
    let (mut app, _codex_home) = make_history_test_app().await?;
    let thread_id = create_history_rollout(
        &app.config,
        ThreadHistoryMode::Paginated,
        "paginated background task",
    )?;
    let (mut app_server, requests, proxy) = start_recording_app_server_with_history(
        &app.config,
        HistoryCapabilities::LegacyOnly,
        /*blocked_thread_list*/ None,
        /*failed_thread_name*/ None,
        crate::app_server_session::ThreadParamsMode::Embedded,
        LoaderOverrides::default(),
    )
    .await?;
    app_server.start_thread(&app.config).await?;

    app.stop_agents_overview_thread(&mut app_server, thread_id)
        .await;

    let include_turns = recorded_params(&requests, "thread/read")
        .into_iter()
        .map(|params| params["includeTurns"].as_bool().unwrap_or(false))
        .collect::<Vec<_>>();
    assert_eq!(include_turns, vec![false, true]);
    assert!(recorded_params(&requests, "thread/turns/list").is_empty());

    app_server.shutdown().await?;
    proxy.await??;
    Ok(())
}

#[tokio::test]
async fn cold_paginated_subagent_transcript_excludes_inherited_parent_history() -> Result<()> {
    let (app, codex_home) = make_history_test_app().await?;
    let parent_thread_id = create_history_rollout(
        &app.config,
        ThreadHistoryMode::Paginated,
        "parent-only paginated history",
    )?;
    let child_timestamp = "2026-01-02T00-00-01";
    let child_thread_id = ThreadId::from_string(
        &create_fake_parented_rollout_with_source(
            codex_home.path(),
            child_timestamp,
            "2026-01-02T00:00:01Z",
            "child-only paginated history",
            Some(app.config.model_provider_id.as_str()),
            /*git_info*/ None,
            RolloutSessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id,
                depth: 1,
                agent_path: Some(
                    AgentPath::try_from("/root/worker").map_err(color_eyre::eyre::Report::msg)?,
                ),
                agent_nickname: Some("worker".to_string()),
                agent_role: Some("worker".to_string()),
            }),
            parent_thread_id.into(),
            parent_thread_id,
        )
        .map_err(|err| color_eyre::eyre::eyre!("failed to create subagent rollout: {err}"))?,
    )?;
    let child_rollout_path = rollout_path(
        codex_home.path(),
        child_timestamp,
        &child_thread_id.to_string(),
    );
    let mut child_lines = std::fs::read_to_string(&child_rollout_path)?
        .lines()
        .map(serde_json::from_str::<serde_json::Value>)
        .collect::<Result<Vec<_>, _>>()?;
    let mut meta = child_lines.remove(/*index*/ 0);
    meta["payload"]["history_mode"] = serde_json::json!("paginated");
    meta["payload"]["subagent_history_start_ordinal"] = serde_json::json!(3);
    meta["ordinal"] = serde_json::json!(0);
    for (index, line) in child_lines.iter_mut().enumerate() {
        line["ordinal"] = serde_json::json!(index + 3);
    }
    let rollout_record = |ordinal: usize, kind: &str, payload: serde_json::Value| {
        serde_json::json!({
            "timestamp": "2026-01-02T00:00:01Z",
            "ordinal": ordinal,
            "type": kind,
            "payload": payload,
        })
    };
    let inherited_response = rollout_record(
        /*ordinal*/ 1,
        "response_item",
        serde_json::json!({
            "type": "message",
            "role": "user",
            "content": [{
                "type": "input_text",
                "text": "parent-only paginated history",
            }],
        }),
    );
    let inherited_event = rollout_record(
        /*ordinal*/ 2,
        "event_msg",
        serde_json::json!({
            "type": "user_message",
            "message": "parent-only paginated history",
            "kind": "plain",
        }),
    );
    let lines = std::iter::once(meta)
        .chain([inherited_response, inherited_event])
        .chain(child_lines)
        .chain([
            rollout_record(
                /*ordinal*/ 5,
                "event_msg",
                serde_json::json!({
                    "type": "task_started",
                    "turn_id": "child-visible-turn",
                    "model_context_window": null,
                }),
            ),
            rollout_record(
                /*ordinal*/ 6,
                "event_msg",
                serde_json::json!({
                    "type": "item_completed",
                    "thread_id": child_thread_id,
                    "turn_id": "child-visible-turn",
                    "item": {
                        "type": "UserMessage",
                        "id": "child-visible-user",
                        "content": [{
                            "type": "text",
                            "text": "child-only paginated history",
                        }],
                    },
                }),
            ),
        ])
        .map(|line| line.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(child_rollout_path, format!("{lines}\n"))?;
    let (mut app_server, requests, proxy) = start_recording_app_server(
        &app.config,
        /*blocked_thread_list*/ None,
        /*failed_thread_name*/ None,
    )
    .await?;

    let resumed = app_server
        .resume_thread(
            &app.local_settings,
            app.config.clone(),
            child_thread_id,
            crate::app_server_session::ResumeModelSettings::RestoreFromThread,
        )
        .await?;
    let child_turn_page = app_server
        .thread_turns_page(
            child_thread_id,
            /*cursor*/ None,
            crate::app_server_session::INITIAL_HISTORY_TURN_LIMIT,
        )
        .await?;
    let child_item_page = app_server
        .thread_items_page(
            child_thread_id,
            /*turn_id*/ None,
            /*cursor*/ None,
            /*limit*/ 16,
        )
        .await?;
    let [child_turn] = child_turn_page.data.as_slice() else {
        panic!("paginated subagent should expose exactly one child turn");
    };
    let [child_entry] = child_item_page.data.as_slice() else {
        panic!("paginated subagent should expose exactly one child message");
    };
    let ThreadItemPayload::UserMessage { content, .. } = &child_entry.item.payload else {
        panic!("paginated subagent should expose its child user message");
    };
    assert_eq!(resumed.session.thread_id, child_thread_id);
    assert_eq!(child_entry.turn_id, child_turn.id);
    assert_eq!(
        content,
        &[UserInput::Text {
            text: "child-only paginated history".to_string(),
            text_elements: Vec::new(),
        }],
    );
    assert_eq!(
        resumed
            .turns
            .iter()
            .flat_map(Turn::item_payloads)
            .collect::<Vec<_>>(),
        vec![&child_entry.item.payload],
    );

    let cells = crate::thread_transcript::load_session_transcript(
        &mut app_server,
        child_thread_id,
        crate::thread_transcript::RawReasoningVisibility::Hidden,
        Some(&app.config),
    )
    .await?;
    let visible_history = cells
        .iter()
        .map(|cell| lines_to_single_string(&cell.display_lines(/*width*/ 80)))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(visible_history.contains("child-only paginated history"));
    assert!(!visible_history.contains("parent-only paginated history"));
    assert!(
        recorded_params(&requests, "thread/read")
            .iter()
            .all(|params| params["includeTurns"] != true)
    );

    app_server.shutdown().await?;
    proxy.await??;
    Ok(())
}

#[tokio::test]
async fn managed_worktree_transitions_bind_owner_and_preserve_only_fork_history() -> Result<()> {
    use crate::app_event::ManagedWorktreeMode;
    use std::fs;
    use std::process::Command;

    let (mut app, mut events, _op_rx) = make_test_app_with_channels().await;
    let root = tempdir()?;
    let home = dunce::canonicalize(root.path())?.join("home");
    let source = dunce::canonicalize(root.path())?.join("source");
    let project_pool = dunce::canonicalize(root.path())?.join("project-pool");
    fs::create_dir_all(&home)?;
    fs::create_dir_all(source.join(".codex"))?;
    fs::write(
        home.join("config.toml"),
        "[features]\nworktrees = true\napi_key_model_discovery = true\n",
    )?;
    crate::legacy_core::config::set_project_trust_level(
        &home,
        &source,
        codex_protocol::config_types::TrustLevel::Trusted,
    )
    .map_err(|error| color_eyre::eyre::eyre!(error.to_string()))?;
    let destination = format!(
        r#"developer_instructions = "committed policy"
model = "gpt-5.2"
model_reasoning_effort = "high"
[desktop]
git-worktree-root = {}
"#,
        toml::Value::String(project_pool.display().to_string()),
    );
    fs::write(source.join(".codex/config.toml"), destination)?;
    fs::write(source.join("AGENTS.md"), "committed worktree instructions")?;
    for args in [
        vec!["init", "--quiet"],
        vec!["add", "."],
        vec!["commit", "--quiet", "--no-gpg-sign", "-m", "initial"],
    ] {
        let result = Command::new("git")
            .current_dir(&source)
            .args([
                "-c",
                "user.name=Worktree Test",
                "-c",
                "user.email=test@example.invalid",
            ])
            .args(args)
            .output()?;
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
    fs::write(
        source.join(".codex/config.toml"),
        r#"developer_instructions = "dirty policy"
model = "gpt-5.4"
model_reasoning_effort = "low"
"#,
    )?;
    fs::write(source.join("AGENTS.md"), "dirty source instructions")?;
    app.config.codex_home = home.clone().abs();
    app.config.sqlite = SqliteConfig::new_for_testing(home.clone().abs());
    app.config.cwd = source.clone().abs();
    app.harness_overrides.permission_profile = Some(PermissionProfile::workspace_write());
    app.config = app.rebuild_config_for_cwd(source.clone()).await?;
    app.configure_test_session_quiet(test_thread_session(ThreadId::new(), source.clone()));
    let (mut server, requests, proxy) = start_recording_app_server(
        &app.config,
        /*blocked_thread_list*/ None,
        /*failed_thread_name*/ None,
    )
    .await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    app.start_fresh_session(
        &mut tui,
        &mut server,
        FreshSessionStart::PreserveCurrentView(None),
        /*initial_user_message*/ None,
        /*new_thread_name*/ None,
    )
    .await;
    assert_eq!(
        (
            app.chat_widget.current_model(),
            app.config.model_provider_id.as_str(),
            app.chat_widget.current_reasoning_effort()
        ),
        ("gpt-5.4", "openai", Some(ReasoningEffortConfig::Low))
    );
    // Provider selection belongs to host config, not project config.
    let gateway = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::path("/v1/models"))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .set_body_json(crate::test_support::provider_catalog("gateway-model")?),
        )
        .mount(&gateway)
        .await;
    let host_config = home.join("config.toml");
    let contents = fs::read_to_string(&host_config)?;
    fs::write(
        host_config,
        format!(
            r#"model_provider = "gateway"
{contents}
[model_providers.gateway]
name = "Gateway"
base_url = "{url}/v1"
model_catalog_url = "{url}/v1/models"
experimental_bearer_token = "test"
"#,
            url = gateway.uri(),
        ),
    )?;
    let original = app.chat_widget.thread_id().expect("original thread");
    server.thread_inject_items(original, vec![serde_json::from_value(serde_json::json!({
        "type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "managed fork history"}]
    }))?]).await?;
    let manager = codex_worktree::WorktreeManager::new(
        codex_worktree::WorktreeSettings::for_cli(&home, /*desktop*/ None)
            .map_err(|error| color_eyre::eyre::eyre!(error.to_string()))?,
    );
    let mut browser_entries = Vec::new();
    requests.lock().expect("request recorder lock").clear();
    crate::boxed_future!(app.handle_event(
        &mut tui,
        &mut server,
        AppEvent::StartManagedWorktree {
            mode: ManagedWorktreeMode::Fork,
            name: None,
        },
    ))
    .await?;
    complete_managed_worktree_creation(&mut app, &mut tui, &mut server, &mut events).await?;
    assert_eq!(app.chat_widget.thread_id(), Some(original));
    assert!(recorded_params(&requests, "thread/fork").is_empty());
    let unused = manager
        .list(&source)
        .map_err(|error| color_eyre::eyre::eyre!(error.to_string()))?
        .pop()
        .expect("unused checkout");
    browser_entries.push(crate::worktree_browser::Entry {
        root: unused.root.clone(),
        cwd: unused.cwd.clone(),
        owner: crate::worktree_browser::Owner::None,
    });
    assert_eq!(
        manager
            .owner(&unused.root)
            .map_err(|error| color_eyre::eyre::eyre!(error.to_string()))?,
        None
    );
    let error = std::iter::from_fn(|| events.try_recv().ok())
        .filter_map(|event| match event {
            AppEvent::InsertHistoryCell(cell) => {
                Some(lines_to_single_string(&cell.display_lines(/*width*/ 500)))
            }
            _ => None,
        })
        .find(|message| message.contains("Cannot fork into this worktree"))
        .expect("fork refusal");
    let (_, with_path) = error
        .split_once("An unused checkout was created at ")
        .expect("checkout marker");
    let (path, _) = with_path
        .split_once("; remove it with")
        .expect("cleanup marker");
    insta::assert_snapshot!(error.replace(path, "<CHECKOUT>"), @"■ Cannot fork into this worktree because developer instructions differ. Start a new conversation instead. An unused checkout was created at <CHECKOUT>; remove it with `git worktree remove <checkout-path>` from the source repository.");
    let retained = std::iter::from_fn(|| events.try_recv().ok())
        .filter_map(|event| match event {
            AppEvent::InsertHistoryCell(cell) => {
                Some(lines_to_single_string(&cell.display_lines(/*width*/ 500)))
            }
            _ => None,
        })
        .find(|message| message.contains("A checkout was retained at"))
        .expect("post-allocation recovery message");
    let (_, with_path) = retained
        .split_once("A checkout was retained at ")
        .expect("retained checkout marker");
    let (path, _) = with_path
        .split_once("; remove it with")
        .expect("retained checkout cleanup marker");
    assert_eq!(
        dunce::canonicalize(path)?,
        dunce::canonicalize(&unused.root)?
    );
    assert!(retained.contains("git worktree remove <checkout-path>"));
    fs::write(
        source.join(".codex/config.toml"),
        r#"developer_instructions = "committed policy"
[features]
terminal_visualization_instructions = true
"#,
    )?;
    app.config = app.rebuild_config_for_cwd(source.clone()).await?;
    requests.lock().expect("request recorder lock").clear();
    crate::boxed_future!(app.handle_event(
        &mut tui,
        &mut server,
        AppEvent::StartManagedWorktree {
            mode: ManagedWorktreeMode::Fork,
            name: None,
        },
    ))
    .await?;
    complete_managed_worktree_creation(&mut app, &mut tui, &mut server, &mut events).await?;
    assert_eq!(app.chat_widget.thread_id(), Some(original));
    assert!(recorded_params(&requests, "thread/fork").is_empty());
    let feature_mismatch_checkout = manager
        .list(&source)
        .map_err(|error| color_eyre::eyre::eyre!(error.to_string()))?
        .into_iter()
        .find(|checkout| checkout.cwd != unused.cwd)
        .expect("feature mismatch leaves an unused checkout");
    browser_entries.push(crate::worktree_browser::Entry {
        root: feature_mismatch_checkout.root,
        cwd: feature_mismatch_checkout.cwd,
        owner: crate::worktree_browser::Owner::None,
    });
    while events.try_recv().is_ok() {}
    crate::boxed_future!(app.handle_event(
        &mut tui,
        &mut server,
        AppEvent::StartManagedWorktree {
            mode: ManagedWorktreeMode::New,
            name: None,
        },
    ))
    .await?;
    assert_eq!(app.chat_widget.thread_id(), Some(original));
    drain_managed_worktree_start(&mut app, &mut server).await;
    assert!(app.pending_managed_worktree_creation);
    let created = loop {
        let event = tokio::time::timeout(Duration::from_secs(15), events.recv())
            .await?
            .ok_or_else(|| color_eyre::eyre::eyre!("worktree completion channel closed"))?;
        if let AppEvent::ManagedWorktreeCreated(created) = event {
            break created;
        }
    };
    let stale_checkout = created
        .result
        .as_ref()
        .expect("created checkout")
        .1
        .root
        .clone();
    let stale_cwd = created
        .result
        .as_ref()
        .expect("created checkout")
        .1
        .cwd
        .clone();
    app.bind_task_root(ThreadId::new());
    crate::boxed_future!(app.handle_event(
        &mut tui,
        &mut server,
        AppEvent::ManagedWorktreeCreated(created),
    ))
    .await?;
    let created = app
        .pending_managed_worktree_created
        .take()
        .expect("deferred checkout completion");
    app.finish_managed_worktree(*created).await;
    app.bind_task_root(original);
    assert_eq!(app.chat_widget.thread_id(), Some(original));
    assert!(!app.pending_managed_worktree_creation);
    let stale_error = std::iter::from_fn(|| events.try_recv().ok())
        .filter_map(|event| match event {
            AppEvent::InsertHistoryCell(cell) => {
                Some(lines_to_single_string(&cell.display_lines(/*width*/ 500)))
            }
            _ => None,
        })
        .find(|message| message.contains("A checkout was retained at"))
        .expect("stale creation recovery message");
    assert!(stale_error.contains(&stale_checkout.display().to_string()));
    assert!(stale_error.contains("git worktree remove <checkout-path>"));
    assert_eq!(
        manager
            .owner(&stale_checkout)
            .map_err(|error| color_eyre::eyre::eyre!(error.to_string()))?,
        None
    );
    browser_entries.push(crate::worktree_browser::Entry {
        root: stale_checkout,
        cwd: stale_cwd,
        owner: crate::worktree_browser::Owner::None,
    });
    // Only a fresh checkout should replace the committed model with the gateway default.
    server.catalogs.bootstrap_provider = Some("gateway".into());
    // Another client can move the active chat while the app still caches the previous cwd.
    app.config.cwd = home.clone().abs();
    // Only the dirty source names this profile. The checkout uses its committed settings.
    app.harness_overrides.permission_profile = None;
    fs::write(
        source.join(".codex/config.toml"),
        "default_permissions = 'server-only'\n",
    )?;
    for mode in [ManagedWorktreeMode::New, ManagedWorktreeMode::Fork] {
        requests.lock().expect("request recorder lock").clear();
        let previous = app.chat_widget.thread_id();
        let previous_rollout = app.chat_widget.rollout_path().expect("previous rollout");
        crate::boxed_future!(app.handle_event(
            &mut tui,
            &mut server,
            AppEvent::StartManagedWorktree {
                mode,
                name: Some(format!("{mode:?} worktree")),
            },
        ))
        .await?;
        complete_managed_worktree_creation(&mut app, &mut tui, &mut server, &mut events).await?;
        let replacement = app.chat_widget.thread_id().expect("replacement thread");
        assert_ne!(Some(replacement), previous);
        assert_eq!(
            app.chat_widget.thread_name(),
            Some(format!("{mode:?} worktree"))
        );
        let cwd = app.config.cwd.as_path().canonicalize()?;
        let checkouts = manager
            .list(&source)
            .map_err(|error| color_eyre::eyre::eyre!(error.to_string()))?;
        let checkout = checkouts
            .iter()
            .find(|checkout| checkout.cwd.canonicalize().ok().as_ref() == Some(&cwd))
            .expect("managed checkout");
        browser_entries.push(crate::worktree_browser::Entry {
            root: checkout.root.clone(),
            cwd: checkout.cwd.clone(),
            owner: crate::worktree_browser::Owner::Unavailable(replacement),
        });
        assert!(checkout.root.starts_with(home.join("worktrees")));
        assert!(!project_pool.exists());
        assert_eq!(
            manager
                .owner(&checkout.root)
                .map_err(|error| color_eyre::eyre::eyre!(error.to_string()))?,
            Some(replacement.to_string())
        );
        assert_eq!(
            app.config.developer_instructions.as_deref(),
            Some("committed policy")
        );
        assert_eq!(
            fs::read_to_string(checkout.cwd.join("AGENTS.md"))?,
            "committed worktree instructions"
        );
        let fork = matches!(mode, ManagedWorktreeMode::Fork);
        let method = if fork { "thread/fork" } else { "thread/start" };
        let params = recorded_params(&requests, method);
        assert_eq!(params.len(), 1);
        assert_eq!(
            [
                params[0]["model"].as_str(),
                params[0]["modelProvider"].as_str(),
                params[0]["config"]["model_reasoning_effort"].as_str(),
            ],
            if fork {
                [Some("gpt-5.2"), Some("gateway"), Some("high")]
            } else {
                [Some("gateway-model"), Some("gateway"), Some("medium")]
            }
        );
        assert_eq!(app.config.model_provider_id, "gateway");
        // Injection flushes and materializes a new thread's otherwise lazy rollout.
        server.thread_inject_items(replacement, vec![serde_json::from_value(serde_json::json!({
            "type": "message", "role": "assistant", "content": [{"type": "output_text", "text": format!("replacement persistence probe {mode:?}")}]
        }))?]).await?;
        let rollout = app.chat_widget.rollout_path().expect("replacement rollout");
        let mut history = fs::read(&rollout)?;
        let metadata = codex_rollout::read_session_meta_line(&rollout).await?;
        assert_eq!(metadata.meta.history_base.is_some(), fork);
        if let Some(base) = metadata.meta.history_base {
            assert!(fork, "New must not inherit history");
            assert_eq!(Some(base.thread_id), previous);
            let parent = fs::read(&previous_rollout)?;
            history.extend_from_slice(
                parent
                    .get(..usize::try_from(base.end_byte_offset)?)
                    .expect("valid inherited prefix"),
            );
        }
        let history = String::from_utf8(history)?;
        assert!(!history.contains("managed fork history"));
        if fork {
            assert!(history.contains("replacement persistence probe New"));
        }
        let attached = server
            .thread_read(replacement, /*include_turns*/ false)
            .await?;
        assert_eq!(attached.cwd.as_path().canonicalize()?, cwd);
    }
    browser_entries.sort_by(|left, right| left.cwd.cmp(&right.cwd));
    let nested = source.join("browser-only");
    fs::create_dir(&nested)?;
    assert_eq!(
        crate::worktree_browser::list(home.clone(), nested)
            .await
            .map_err(|error| color_eyre::eyre::eyre!(error.to_string()))?,
        browser_entries
    );
    let unowned = manager
        .create(&codex_worktree::CreateWorktree {
            source_cwd: source.clone(),
            base: None,
        })
        .map_err(|error| color_eyre::eyre::eyre!(error.to_string()))?;
    browser_entries.push(crate::worktree_browser::Entry {
        root: unowned.root.clone(),
        cwd: unowned.cwd.clone(),
        owner: crate::worktree_browser::Owner::None,
    });
    browser_entries.sort_by(|left, right| left.cwd.cmp(&right.cwd));
    for owner in [None, Some("not-a-thread-uuid")] {
        if let Some(owner) = owner {
            manager
                .bind_thread(&unowned.root, owner)
                .map_err(|error| color_eyre::eyre::eyre!(error.to_string()))?;
        }
        assert_eq!(
            crate::worktree_browser::list(home.clone(), source.clone())
                .await
                .map_err(|error| color_eyre::eyre::eyre!(error.to_string()))?,
            browser_entries
        );
    }
    let missing_owner = ThreadId::new();
    let missing_checkout = manager
        .create(&codex_worktree::CreateWorktree {
            source_cwd: source.clone(),
            base: None,
        })
        .map_err(|error| color_eyre::eyre::eyre!(error.to_string()))?;
    manager
        .bind_thread(&missing_checkout.root, &missing_owner.to_string())
        .map_err(|error| color_eyre::eyre::eyre!(error.to_string()))?;
    let (browser_tx, mut browser_rx) = tokio::sync::mpsc::unbounded_channel();
    crate::worktree_browser::fetch(
        crate::worktree_browser::Request {
            id: uuid::Uuid::new_v4(),
            cwd: source.clone(),
            thread_id: Some(original),
        },
        home.clone(),
        server.request_handle(),
        crate::app_event_sender::AppEventSender::new(browser_tx),
    );
    let Some(AppEvent::ManagedWorktreesLoaded {
        result: Ok(entries),
        ..
    }) = tokio::time::timeout(
        std::time::Duration::from_secs(/*secs*/ 5),
        browser_rx.recv(),
    )
    .await?
    else {
        panic!("browser must return annotated worktrees");
    };
    assert_eq!(
        entries
            .iter()
            .find(|entry| entry.root == missing_checkout.root)
            .map(|entry| &entry.owner),
        Some(&crate::worktree_browser::Owner::Unavailable(missing_owner))
    );
    app.start_fresh_session(
        &mut tui,
        &mut server,
        FreshSessionStart::PreserveCurrentView(None),
        /*initial_user_message*/ None,
        /*new_thread_name*/ None,
    )
    .await;
    let unsaved = app.chat_widget.thread_id().expect("unsaved thread");
    let path = app.chat_widget.rollout_path();
    assert!(path.is_none_or(|path| !rollout_path_is_resumable(&path)));
    let completed = test_turn("completed-unsaved-turn", TurnStatus::Completed, Vec::new());
    app.threads.thread_event_channels[&unsaved]
        .store
        .lock()
        .await
        .set_turns(vec![completed]);
    let extra = dunce::canonicalize(root.path())?.join("shared");
    fs::create_dir(&extra)?;
    for mode in [ManagedWorktreeMode::Fork, ManagedWorktreeMode::New] {
        if mode == ManagedWorktreeMode::New {
            app.harness_overrides.additional_writable_roots = vec![extra.clone()];
            app.threads.overview.requested_permission_profiles.insert(
                unsaved,
                PermissionProfileSelection {
                    profile_id: ":workspace".into(),
                    approval_policy: None,
                    approvals_reviewer: None,
                    display_label: "Workspace".into(),
                },
            );
        }
        requests.lock().expect("request recorder lock").clear();
        crate::boxed_future!(app.handle_event(
            &mut tui,
            &mut server,
            AppEvent::StartManagedWorktree { mode, name: None },
        ))
        .await?;
        drain_managed_worktree_start(&mut app, &mut server).await;
        let is_new = mode == ManagedWorktreeMode::New;
        if is_new {
            complete_managed_worktree_creation(&mut app, &mut tui, &mut server, &mut events)
                .await?;
        }
        assert_eq!(app.chat_widget.thread_id() != Some(unsaved), is_new);
        if is_new {
            assert_eq!(
                recorded_params(&requests, "thread/start")[0]["runtimeWorkspaceRoots"],
                serde_json::json!([app.config.cwd, extra])
            );
        }
        assert_eq!(recorded_params(&requests, "thread/fork").len(), 0);
    }
    let saved_owner = entries
        .iter()
        .find_map(|entry| match &entry.owner {
            crate::worktree_browser::Owner::Resumable(thread) => Some(thread.clone()),
            _ => None,
        })
        .expect("browser should resolve a saved owner");
    // Archive stops the writer; unarchive leaves a stored thread eligible for compression.
    server.thread_archive(saved_owner.id).await?;
    let saved_path = server
        .thread_unarchive(saved_owner.id)
        .await?
        .path
        .expect("saved rollout path");
    fs::OpenOptions::new()
        .write(true)
        .open(&saved_path)?
        .set_times(std::fs::FileTimes::new().set_modified(
            std::time::SystemTime::now() - std::time::Duration::from_secs(8 * 24 * 60 * 60),
        ))?;
    codex_rollout::spawn_rollout_compression_worker(
        home.clone(),
        codex_rollout::RolloutCompressionTrigger::Startup,
    );
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while saved_path.exists() || !saved_path.with_extension("jsonl.zst").is_file() {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await?;
    let (browser_tx, mut browser_rx) = tokio::sync::mpsc::unbounded_channel();
    crate::worktree_browser::fetch(
        crate::worktree_browser::Request {
            id: uuid::Uuid::new_v4(),
            cwd: source.clone(),
            thread_id: Some(original),
        },
        home.clone(),
        server.request_handle(),
        crate::app_event_sender::AppEventSender::new(browser_tx),
    );
    let Some(AppEvent::ManagedWorktreesLoaded {
        result: Ok(compressed_entries),
        ..
    }) = tokio::time::timeout(std::time::Duration::from_secs(10), browser_rx.recv()).await?
    else {
        panic!("browser must return compressed owner metadata");
    };
    assert!(compressed_entries.iter().any(|entry| matches!(
        &entry.owner,
        crate::worktree_browser::Owner::Resumable(thread) if thread.id == saved_owner.id
    )));
    server.thread_archive(saved_owner.id).await?;
    let (browser_tx, mut browser_rx) = tokio::sync::mpsc::unbounded_channel();
    crate::worktree_browser::fetch(
        crate::worktree_browser::Request {
            id: uuid::Uuid::new_v4(),
            cwd: source.clone(),
            thread_id: Some(original),
        },
        home,
        server.request_handle(),
        crate::app_event_sender::AppEventSender::new(browser_tx),
    );
    let Some(AppEvent::ManagedWorktreesLoaded {
        result: Ok(entries),
        ..
    }) = tokio::time::timeout(
        std::time::Duration::from_secs(/*secs*/ 10),
        browser_rx.recv(),
    )
    .await?
    else {
        panic!("browser must return archived owner metadata");
    };
    assert!(entries.iter().any(|entry| matches!(
        &entry.owner,
        crate::worktree_browser::Owner::Archived(thread) if thread.id == saved_owner.id
    )));
    server.shutdown().await?;
    proxy.await??;
    Ok(())
}

#[test]
fn changing_directory_preserves_project_trust_permissions_history_and_hooks() -> Result<()> {
    run_embedded_tui_scenario("tui-change-directory", change_directory_scenario)
}

fn run_embedded_tui_scenario(
    name: &str,
    scenario: impl AsyncFnOnce() -> Result<()> + Send + 'static,
) -> Result<()> {
    // The TUI and embedded app-server load full configurations on the same test thread.
    const TEST_STACK_SIZE_BYTES: usize = 16 * 1024 * 1024;
    std::thread::Builder::new()
        .name(name.to_owned())
        .stack_size(TEST_STACK_SIZE_BYTES)
        .spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?
                .block_on(boxed_future!(scenario()))
        })?
        .join()
        .expect("embedded TUI test thread panicked")
}

async fn change_directory_scenario() -> Result<()> {
    use codex_protocol::config_types::TrustLevel as T;
    use serde_json::json;
    use std::fs;

    let (mut app, mut events, _op_rx) = make_test_app_with_channels().await;
    let codex_home = tempdir()?;
    app.config.codex_home = codex_home.path().to_path_buf().abs();
    app.config.sqlite = SqliteConfig::new_for_testing(codex_home.path().abs());
    app.harness_overrides.permission_profile = Some(PermissionProfile::workspace_write());
    // The server must support workspace-write for the denied override case below.
    fs::write(
        codex_home.path().join("config.toml"),
        "windows.sandbox = 'unelevated'\n",
    )?;
    let names = ["root", "trusted", "unknown", "untrusted", "p", "failure"];
    let [current, trusted, unknown, untrusted, mismatch, failed] =
        names.map(|name| codex_home.path().join(name));
    fs::create_dir_all(&current)?;
    for directory in [&trusted, &unknown, &untrusted, &mismatch, &failed] {
        fs::create_dir_all(directory.join(".codex"))?;
        fs::write(directory.join(".codex/config.toml"), "")?;
    }
    let contents = "developer_instructions = \"destination policy\"\nmodel_reasoning_effort = \"high\"\napproval_policy = \"on-request\"\n[tui]\ntheme = \"dracula\"\nmouse_scroll_speed = 1.75\n[tui.keymap.global]\nopen_transcript = \"f12\"";
    fs::write(trusted.join(".codex/config.toml"), contents)?;
    let agents = trusted.join("AGENTS.md");
    fs::write(&agents, "Follow destination project instructions.")?;
    let hooks = r#"{"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"x"}]}]}}"#;
    fs::write(trusted.join(".codex/hooks.json"), hooks)?;
    let contents = "default_permissions = \"dev\"\n[permissions.dev.filesystem]\n\":root\" = \"write\"\n[tui.keymap.global]\nopen_transcript = \"ctrl-l\"";
    fs::write(mismatch.join(".codex/config.toml"), contents)?;
    let requirements = codex_home.path().join("requirements.toml");
    let rules = "allowed_approval_policies=[\"untrusted\"]\nallowed_sandbox_modes=[\"read-only\"]";
    fs::write(&requirements, rules)?;
    fs::create_dir_all(unknown.join(".codex"))?;
    for dir in [&trusted, &untrusted, &mismatch, &failed] {
        let trust = [T::Trusted, T::Untrusted][usize::from(dir == &untrusted)];
        crate::legacy_core::config::set_project_trust_level(codex_home.path(), dir, trust)
            .map_err(|error| color_eyre::eyre::eyre!(error.to_string()))?;
    }
    app.config.cwd = current.clone().abs();
    app.configure_test_session_quiet(test_thread_session(ThreadId::new(), current.clone()));
    let unloaded = create_history_rollout(&app.config, ThreadHistoryMode::Legacy, "Saved agent")?;
    let (no_list, nick, role, runtime, background) = (None, None, None, None, Some("background"));
    let (mut server, requests, proxy) =
        start_recording_app_server(&app.config, no_list, background).await?;
    let (rec, plain, req) = (recorded_params, crate::key_hint::plain, &requests);
    let mut tui = crate::tui::test_support::make_test_tui()?;
    app.start_fresh_session(
        &mut tui,
        &mut server,
        FreshSessionStart::PreserveCurrentView(None),
        /*initial_user_message*/ None,
        Some("Previous project".to_string()),
    )
    .await;
    let original = app.chat_widget.thread_id().expect("original thread");
    let rollout = app.chat_widget.rollout_path().expect("original rollout");
    let json = r#"{"type":"message","role":"assistant","content":[{"type":"output_text","text":"saved history"}]}"#;
    let item = serde_json::from_str(json)?;
    server.thread_inject_items(original, vec![item]).await?;
    let tracked = server.start_thread(&app.config).await?;
    let (child, capacity) = (tracked.session.thread_id, THREAD_EVENT_CHANNEL_CAPACITY);
    let channel = ThreadEventChannel::new_with_session(capacity, tracked.session, tracked.turns);
    app.threads.thread_event_channels.insert(child, channel);
    app.agents_mut()
        .upsert(child, nick, role, /*is_closed*/ false);
    let store = app.threads.thread_event_channels[&child].store.clone();
    let config_path = codex_home.path().join("config.toml");
    let original_user_config = fs::read_to_string(&config_path).ok();
    let (local, url) = (app.environment_manager.clone(), Some("ws://[::1]".into()));
    let remote = Arc::new(EnvironmentManager::create_for_tests(url, runtime).await);
    let mut history = || {
        std::iter::from_fn(|| events.try_recv().ok())
            .filter_map(|event| match event {
                AppEvent::InsertHistoryCell(cell) => Some(cell),
                _ => None,
            })
            .map(|cell| lines_to_single_string(&cell.transcript_lines(/*width*/ 200)))
            .collect::<Vec<_>>()
    };
    let change = |thread_id, path: &str| AppEvent::ChangeWorkingDirectory {
        thread_id,
        requested_cwd: path.into(),
    };
    let mut stale_config = app.rebuild_config_for_cwd(untrusted.clone()).await?;
    stale_config.active_project.trust_level = None;
    app.app_server_target = crate::AppServerTarget::LocalDaemon {
        endpoint: crate::resolve_remote_addr("ws://127.0.0.1:8765")?,
        allow_embedded_fallback: false,
    };
    history();
    assert!(
        app.confirm_directory_trust(
            &mut tui,
            &mut server,
            &mut stale_config,
            &untrusted,
            crate::onboarding::DirectoryTrustOptions {
                cancel: Some(crate::onboarding::TrustCancelAction::CurrentTask),
                ..Default::default()
            },
            /*startup_draft*/ None,
        )
        .await
        .is_err()
    );
    assert_snapshot!(history().join(""), @"■ Unable to check folder trust: Folder trust changed. Reopen the destination with its restricted settings.");
    app.app_server_target = crate::AppServerTarget::Embedded;
    for (path, kind, expected) in [
        ("missing", "local", "Cannot access directory"),
        ("../config.toml", "local", "Not a directory"),
        (r"C:\bad", "workspace", "not supported for remote"),
        ("~", "executor", "not supported for remote"),
        ("../trusted", "stale", "requires an idle primary session"),
        ("../trusted", "running", "another agent is running"),
        ("../trusted", "active", "another agent is running"),
        ("../trusted", "mcp", "inventory is still loading"),
        ("../unknown", "main", "background terminal"),
        ("../unknown", "child", "background terminal"),
        ("../trusted", "approval", "approval policy override"),
        ("../trusted", "profile", "permission profile override"),
        ("../trusted", "reviewer", "reviewer"),
        ("../trusted", "standalone_reviewer", "reviewer"),
        ("../p", "named", "different settings"),
        ("../failure", "sandbox", "different settings"),
        ("../failure", "sandbox_mode", "different settings"),
        ("../trusted", "legacy", "different settings"),
        (
            "../trusted",
            "restored",
            "Permission profile cannot be preserved",
        ),
        ("../p", "keymap", "open_transcript"),
    ] {
        app.config.approvals_reviewer = ApprovalsReviewer::User;
        if matches!(kind, "reviewer" | "standalone_reviewer") {
            app.config.approvals_reviewer = ApprovalsReviewer::AutoReview;
            fs::write(&requirements, "allowed_approvals_reviewers = [\"user\"]")?;
        }
        app.agents_mut().set_running(child, kind == "running");
        store.lock().await.active_turn_id = (kind == "active").then(|| "active".into());
        app.loader_overrides.system_requirements_path = matches!(
            kind,
            "approval" | "profile" | "reviewer" | "standalone_reviewer"
        )
        .then_some(requirements.clone());
        app.runtime_approvals_reviewer_override =
            matches!(kind, "reviewer" | "standalone_reviewer")
                .then_some(ApprovalsReviewer::AutoReview);
        app.harness_overrides.permission_profile =
            (kind != "named").then_some(PermissionProfile::workspace_write());
        app.runtime_approval_policy_override = (kind == "approval").then_some(
            RuntimeApprovalPolicyOverride::Explicit(AskForApproval::OnRequest),
        );
        let mut profile = RuntimePermissionProfileOverride::from_config(&app.config);
        profile.active_permission_profile =
            (kind == "named").then(|| ActivePermissionProfile::new("dev"));
        if kind == "restored" {
            profile.permission_profile = PermissionProfile::workspace_write_with(
                &[failed.clone().abs()],
                codex_protocol::permissions::NetworkSandboxPolicy::Restricted,
                /*exclude_tmpdir_env_var*/ false,
                /*exclude_slash_tmp*/ false,
            );
            profile.turn_override = RuntimePermissionProfileTurnOverride::Preserve;
        }
        app.runtime_permission_profile_override =
            matches!(kind, "profile" | "reviewer" | "named" | "restored").then_some(profile);
        app.app_server_target = crate::AppServerTarget::Embedded;
        if matches!(kind, "sandbox" | "sandbox_mode") {
            app.harness_overrides.permission_profile = None;
            if kind == "sandbox" {
                app.harness_overrides.sandbox_mode = Some(SandboxMode::WorkspaceWrite);
            } else {
                app.cli_kv_overrides
                    .push(("sandbox_mode".into(), "workspace-write".into()));
            }
            let launch = app.rebuild_config_for_cwd(current.clone()).await?;
            app.prepare_fresh_permission_overrides(Some(&launch));
            fs::write(
                failed.join(".codex/config.toml"),
                "sandbox_workspace_write.network_access = true",
            )?;
        }
        if kind == "legacy" {
            app.cli_kv_overrides.push((
                "sandbox_workspace_write.network_access".into(),
                false.into(),
            ));
            let launch = app.rebuild_config_for_cwd(current.clone()).await?;
            app.cli_kv_overrides.pop();
            app.prepare_fresh_permission_overrides(Some(&launch));
            app.harness_overrides.permission_profile = Some(PermissionProfile::Disabled);
        }
        if kind == "workspace" {
            let endpoint = crate::resolve_remote_addr("ws://127.0.0.1:8765")?;
            app.app_server_target = crate::AppServerTarget::Remote { endpoint };
        }
        app.environment_manager = [&local, &remote][usize::from(kind == "executor")].clone();
        requests.lock().expect("request recorder lock").clear();
        if kind == "mcp" {
            let loading = history_cell::new_mcp_inventory_loading;
            app.transcript_cells
                .push(Arc::new(loading(/*animations_enabled*/ false)));
        } else if kind == "child" {
            app.threads.thread_event_channels.remove(&child);
        }
        if kind == "legacy" {
            tui.pause_events();
            app.new_agents_overview_session(&mut tui, &mut server, Some(trusted.clone()))
                .await?;
            assert!(recorded_params(&requests, "thread/start").is_empty());
            history();
        }
        let thread_id = [original, ThreadId::new()][usize::from(kind == "stale")];
        app.handle_event(&mut tui, &mut server, change(thread_id, path))
            .await?;
        if let Some(pending) = app.pending_working_directory_change.take() {
            Box::pin(app.finish_working_directory_change(&mut tui, &mut server, pending)).await;
        }
        if matches!(kind, "sandbox" | "sandbox_mode") {
            app.harness_overrides.sandbox_mode = None;
            if kind == "sandbox_mode" {
                app.cli_kv_overrides.pop();
            }
            fs::write(failed.join(".codex/config.toml"), "")?;
        }
        assert_eq!(app.chat_widget.thread_id(), Some(original));
        assert_eq!(app.config.cwd, current.clone().abs());
        assert!(app.runtime_working_directory_override.is_none());
        assert!(
            recorded_params(&requests, "thread/start").is_empty(),
            "{kind}"
        );
        assert!(
            recorded_params(&requests, "thread/fork").is_empty(),
            "{kind}"
        );
        let listed = recorded_params(&requests, "thread/backgroundTerminals/list");
        let mut ids = listed.iter().zip([original, child]);
        assert!(ids.all(|(p, id)| p["threadId"] == id.to_string()));
        assert_eq!(fs::read_to_string(&config_path).ok(), original_user_config);
        let output = history().join("");
        if kind == "mcp" {
            assert_snapshot!(output, @"■ MCP inventory is still loading.");
        } else if matches!(kind, "main" | "child") {
            let blocker = if kind == "main" { original } else { child };
            insta::allow_duplicates! {
                assert_snapshot!(output.replace(&blocker.to_string(), "<thread>"), @"■ A background terminal (session 42) in thread <thread> prevents changing the working directory.");
            }
        } else if kind == "restored" {
            assert_snapshot!(output, @"■ Permission profile cannot be preserved by /cd.");
        }
        assert!(output.contains(expected), "{kind}: {output}");
        app.clear_committed_mcp_inventory_loading();
    }
    let tracked = server.start_thread(&app.config).await?;
    let closed = tracked.session.thread_id;
    let channel = ThreadEventChannel::new_with_session(
        THREAD_EVENT_CHANNEL_CAPACITY,
        tracked.session,
        tracked.turns,
    );
    app.threads.thread_event_channels.insert(closed, channel);
    app.agents_mut().mark_closed(child);
    for has_stale_replay_turn in [false, true] {
        app.agents_mut().upsert(
            closed, /*agent_nickname*/ None, /*agent_role*/ None,
            /*is_closed*/ false,
        );
        let channel = app
            .threads
            .thread_event_channels
            .get_mut(&closed)
            .expect("channel");
        channel.store.lock().await.set_turns(vec![test_turn(
            "stale-turn",
            TurnStatus::InProgress,
            Vec::new(),
        )]);
        if has_stale_replay_turn {
            channel.mark_replay_only();
            app.agents_mut().mark_closed(closed);
        } else {
            app.enqueue_thread_notification(closed, thread_closed_notification(closed))
                .await?;
        }
        requests.lock().expect("request recorder lock").clear();
        app.change_working_directory(&mut tui, &mut server, failed.clone().abs())
            .await;
        assert_eq!(
            recorded_params(&requests, "thread/backgroundTerminals/list"),
            vec![json!({"threadId": original.to_string(), "cursor": null, "limit": 1})],
        );
        let output = history().join("");
        insta::allow_duplicates! {
            assert_snapshot!(output, @"■ Failed to change: thread/fork failed during TUI bootstrap: thread/fork failed: forced thread/name/set failure (code -32603)");
        }
    }
    app.agents_mut().upsert(
        child, /*agent_nickname*/ None, /*agent_role*/ None, /*is_closed*/ false,
    );
    app.set_approvals_reviewer_in_app_and_widget(ApprovalsReviewer::AutoReview);
    app.runtime_approvals_reviewer_override = Some(ApprovalsReviewer::AutoReview);
    app.runtime_permission_profile_override =
        Some(RuntimePermissionProfileOverride::from_config(&app.config));
    for (path, expected) in [(&failed, 0), (&trusted, 2)] {
        requests.lock().expect("request recorder lock").clear();
        app.change_working_directory(&mut tui, &mut server, path.clone().abs())
            .await;
        assert_eq!(app.chat_widget.thread_id(), Some(original));
        assert_eq!(app.config.cwd, current.clone().abs());
        assert_eq!(rec(&requests, "thread/unsubscribe").len(), expected);
        assert!(history().join("").contains("change"));
    }
    let removed = recorded_params(&requests, "thread/unsubscribe");
    let archived = recorded_params(&requests, "thread/archive");
    assert_eq!(removed[0]["threadId"], original.to_string());
    assert_eq!(archived[0]["threadId"], removed[1]["threadId"]);
    // An agent can still be in the picker after its runtime has unloaded.
    app.agents_mut().upsert(
        unloaded, /*agent_nickname*/ None, /*agent_role*/ None, /*is_closed*/ false,
    );
    requests.lock().expect("request recorder lock").clear();
    app.handle_event(&mut tui, &mut server, change(original, "../trusted"))
        .await?;
    // Dispatch only queues /cd: configuration loading happens on a fresh loop iteration.
    assert_eq!(app.config.cwd, current.clone().abs());
    let pending = app
        .pending_working_directory_change
        .take()
        .expect("valid /cd queued");
    Box::pin(app.finish_working_directory_change(&mut tui, &mut server, pending)).await;
    let forked = app.chat_widget.thread_id().expect("forked thread");
    assert_ne!(forked, original);
    let forked_rollout = app.chat_widget.rollout_path().expect("forked rollout");
    assert!(fs::read_to_string(&rollout)?.contains("saved history"));
    let copied = fs::read_to_string(&forked_rollout)?;
    let meta = codex_rollout::read_session_meta_line(&forked_rollout).await?;
    let base = meta.meta.history_base;
    assert!(copied.contains("saved history") || base.is_some_and(|h| h.thread_id == original));
    assert_eq!(app.config.cwd, trusted.clone().abs());
    let configured = app.root_session().await.expect("session");
    let source = codex_utils_path_uri::PathUri::from_abs_path(&agents.abs());
    assert!(configured.instruction_source_paths.contains(&source));
    assert_eq!(configured.approvals_reviewer, ApprovalsReviewer::AutoReview);
    let earlier_skills_requests = recorded_params(&requests, "skills/list");
    app.submit_active_thread_op(
        &mut server,
        AppCommand::list_skills(current.clone().abs().into(), /*force_reload*/ true),
    )
    .await?;
    assert_eq!(
        recorded_params(&requests, "skills/list"),
        earlier_skills_requests
    );
    let (cwd, result) = (current.clone().abs().into(), Err("stale skills".into()));
    let skills = AppEvent::SkillsListLoaded { cwd, result };
    let generation = app.chat_widget.plugin_account_generation;
    let plugin_refresh = uuid::Uuid::new_v4();
    app.chat_widget.pending_plugin_mentions_refresh = Some(plugin_refresh);
    let backend = server.backend_id();
    let plugin_mentions = |cwd, request_id| AppEvent::PluginMentionsLoaded {
        generation,
        backend,
        request_id,
        cwd,
        result: Ok(Some(Vec::new())),
    };
    let plugins = plugin_mentions(current.clone(), plugin_refresh);
    let superseded_plugins = plugin_mentions(trusted.clone(), uuid::Uuid::new_v4());
    let diff = AppEvent::DiffResult {
        thread_id: Some(original),
        cwd: current.clone().abs().into(),
        text: "stale diff".to_string(),
    };
    let branch = AppEvent::SyncThreadGitBranch {
        thread_id: original,
        branch: "stale".to_string(),
        cwd: current.clone(),
    };
    for event in [diff, skills, plugins, superseded_plugins, branch] {
        app.handle_event(&mut tui, &mut server, event).await?;
    }
    assert_eq!(
        app.chat_widget.pending_plugin_mentions_refresh,
        Some(plugin_refresh)
    );
    let current_plugins = plugin_mentions(trusted.clone(), plugin_refresh);
    app.handle_event(&mut tui, &mut server, current_plugins)
        .await?;
    assert_eq!(app.chat_widget.pending_plugin_mentions_refresh, None);
    let path = trusted.to_str().expect("trusted path");
    let output = history().join("").replace(path, "<PROJECT>");
    let message = &output[output.rfind('•').expect("change")..];
    assert_snapshot!(message, @"• Working directory changed to: <PROJECT>");
    assert!(!output.contains("stale skills"));
    assert!(app.overlay.is_none());
    assert_eq!(app.keymap.app.open_transcript, vec![plain(KeyCode::F(12))]);
    let anchor = app.runtime_working_directory_override.as_deref();
    assert_eq!(anchor, Some(trusted.as_path()));
    let effort = app.chat_widget.current_reasoning_effort();
    assert_eq!(effort, Some(ReasoningEffortConfig::High));
    let approval = app.config.permissions.approval_policy.value();
    assert_eq!(approval, AskForApproval::OnRequest.to_core());
    let forks = recorded_params(&requests, "thread/fork");
    assert_eq!(forks.len(), 1);
    let params = &forks[0];
    assert_eq!(params["threadId"], serde_json::json!(original.to_string()));
    assert_eq!(params["cwd"], serde_json::json!(trusted));
    assert_eq!(params["approvalsReviewer"].as_str(), Some("auto_review"));
    assert_eq!(params["developerInstructions"], "destination policy");
    assert_eq!(params["deferGoalContinuation"], serde_json::json!(true));
    assert_eq!(&params["runtimeWorkspaceRoots"], &json!([trusted]));
    assert_eq!(rec(&requests, "hooks/list")[0]["cwds"], json!([trusted]));
    for suffix in "start resume settings/update archive".split(' ') {
        assert!(recorded_params(&requests, &format!("thread/{suffix}")).is_empty());
    }
    assert!(rec(req, "thread/metadata/update")[0]["threadId"] == params["threadId"]);
    let removed = recorded_params(&requests, "thread/unsubscribe");
    let expected = [original, child, unloaded];
    assert_eq!(removed.len(), expected.len());
    let found = |id: ThreadId| removed.iter().any(|p| p["threadId"] == id.to_string());
    assert!(expected.into_iter().all(found));
    let retained = server.thread_read(original, /*include_turns*/ false);
    assert_eq!(retained.await?.cwd, current.abs().canonicalize()?.into());
    assert_eq!(app.chat_widget.config_ref().cwd, trusted.clone().abs());
    assert!(render_bottom_popup(&app.chat_widget, /*width*/ 80).contains("SessionStart"));
    app.chat_widget
        .handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    app.harness_overrides.bypass_hook_trust = Some(true);
    requests.lock().expect("request recorder lock").clear();
    app.change_working_directory(&mut tui, &mut server, trusted.clone().abs())
        .await;
    assert!(app.config.bypass_hook_trust && !app.chat_widget.has_active_view());
    assert!(recorded_params(&requests, "hooks/list").is_empty());
    app.harness_overrides.bypass_hook_trust = None;
    app.harness_overrides.permission_profile = None;
    app.runtime_approval_policy_override = Some(RuntimeApprovalPolicyOverride::Restored(
        AskForApproval::OnRequest,
    ));
    app.runtime_permission_profile_override = Some(
        RuntimePermissionProfileOverride::from_restored_config(&app.config),
    );
    requests.lock().expect("request recorder lock").clear();
    app.change_working_directory(&mut tui, &mut server, untrusted.clone().abs())
        .await;
    assert_eq!(app.config.active_project.trust_level, Some(T::Untrusted));
    let approval = app.config.permissions.approval_policy.value();
    assert_eq!(approval, AskForApproval::UnlessTrusted.to_core());
    assert_eq!(rec(req, "thread/fork")[0]["approvalPolicy"], "untrusted");
    let warning = "Project-local config, hooks, and exec policies are disabled";
    assert!(history().iter().any(|line| line.contains(warning)));
    let untrusted_permissions = app
        .config
        .permissions
        .permission_profile()
        .to_legacy_sandbox_policy(&untrusted)?;
    assert_eq!(app.chat_widget.config_panel_tui.mouse_scroll_speed, None);
    app.change_working_directory(&mut tui, &mut server, trusted.clone().abs())
        .await;
    assert_eq!(app.config.cwd.as_path(), trusted);
    assert_eq!(
        app.config.permissions.approval_policy.value(),
        AskForApproval::UnlessTrusted.to_core()
    );
    // The protected .codex directory follows the destination.
    let profile = app.config.permissions.permission_profile();
    assert_eq!(
        profile.to_legacy_sandbox_policy(&trusted)?,
        untrusted_permissions
    );
    assert!(
        !profile
            .file_system_sandbox_policy()
            .can_write_local_path_with_cwd(&trusted.join(".codex/config.toml"), &trusted)
    );
    app.chat_widget.open_config_panel();
    app.chat_widget.handle_key_event(KeyCode::Char('/').into());
    app.chat_widget.handle_paste("mouse scroll speed".into());
    let panel = render_bottom_popup(&app.chat_widget, /*width*/ 120);
    assert!(
        panel
            .lines()
            .any(|line| { line.contains("Mouse scroll speed") && line.contains("1.75×") })
    );
    app.chat_widget.handle_key_event(KeyCode::Enter.into());
    let handoff = std::iter::from_fn(|| events.try_recv().ok())
        .find_map(|event| match event {
            AppEvent::OpenConfigEditor(handoff) => Some(handoff),
            _ => None,
        })
        .expect("mouse scroll speed editor handoff");
    app.chat_widget.open_config_editor(
        handoff,
        crate::config_panel::ResumeCurrentAvailability::Available,
    );
    let picker = render_bottom_popup(&app.chat_widget, /*width*/ 80);
    assert!(picker.contains("1.75× (current)"));

    // Moving up must keep the nested project's metadata protected, even if the
    // server can accept the move with a read-only profile.
    crate::legacy_core::config::set_project_trust_level(
        codex_home.path(),
        codex_home.path(),
        T::Trusted,
    )
    .map_err(|error| color_eyre::eyre::eyre!(error.to_string()))?;
    requests.lock().expect("request recorder lock").clear();
    app.change_working_directory(&mut tui, &mut server, codex_home.path().abs())
        .await;
    assert_eq!(rec(req, "thread/fork").len(), 1);
    let confirmed = app.chat_widget.confirmed_permissions.as_ref().unwrap();
    assert!(
        !confirmed
            .profile
            .file_system_sandbox_policy()
            .can_write_local_path_with_cwd(
                &trusted.join(".codex/config.toml"),
                &confirmed.cwd.to_path_buf()
            )
    );
    server.shutdown().await?;
    proxy.await??;
    Ok(())
}

#[test]
fn fresh_session_keeps_its_name_and_draft_when_cycling_backends() -> Result<()> {
    const TEST_STACK_SIZE_BYTES: usize = 8 * 1024 * 1024;

    std::thread::Builder::new()
        .name("tui-named-fresh-session".to_string())
        .stack_size(TEST_STACK_SIZE_BYTES)
        .spawn(|| {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            runtime.block_on(async {
                let mut app = make_test_app().await;
                let codex_home = tempdir()?;
                app.config.codex_home = codex_home.path().to_path_buf().abs();
                app.config.sqlite = SqliteConfig::new_for_testing(codex_home.path().abs());
                app.config.cli_auth_credentials_store_mode = codex_login::AuthCredentialsStoreMode::File;
                app.local_settings.user_config_path = codex_home.path().join("config.toml").abs();
                let local_project = tempdir()?;
                std::fs::create_dir(local_project.path().join(".git"))?;
                std::fs::write(local_project.path().join(".git/HEAD"), "ref: refs/heads/main\n")?;
                app.launch_cwd = local_project.path().to_path_buf();
                app.config.cwd = local_project.path().abs();
                app.backend_preference_context =
                    super::super::backend_selection::BackendPreferenceContext::new(&app.config, Some(app.launch_cwd.clone()));
                let write_user = |user: &str| {
                    app_test_support::write_chatgpt_auth(
                        codex_home.path(),
                        app_test_support::ChatGptAuthFixture::new("test-token")
                            .chatgpt_user_id(user)
                            .plan_type("plus"),
                        codex_login::AuthCredentialsStoreMode::File,
                    )
                    .expect("write preference user")
                };
                write_user("user-a");
                let project_key = codex_config::loader::project_trust_key(local_project.path());
                let mut expected_defaults = std::collections::BTreeMap::from([
                    (project_key.clone(), std::collections::BTreeMap::from([
                        ("chatgpt:user-b".to_string(), "local".to_string()),
                    ])),
                    ("other-project".to_string(), std::collections::BTreeMap::from([
                        ("chatgpt:user-a".to_string(), "remote.other".to_string()),
                    ])),
                ]);
                app.local_settings.tui.default_hosts = expected_defaults.clone();
                std::fs::write(
                    &app.local_settings.user_config_path,
                    toml::to_string(&serde_json::json!({
                        "projects": { (project_key.clone()): { "trust_level": "trusted" } },
                        "tui": { "default_hosts": expected_defaults },
                    }))?,
                )?;
                let (mut app_server, requests, proxy) = start_recording_app_server(
                    &app.config,
                    /*blocked_thread_list*/ None,
                    /*failed_thread_name*/ None,
                )
                .await?;
                let mut tui = crate::tui::test_support::make_test_tui()?;
                let init = app.chatwidget_init_for_forked_or_resumed_thread(
                    &mut tui, app.config.clone(), /*initial_user_message*/ None,
                );
                app.replace_chat_widget(ChatWidget::new_with_app_event(init));

                app.start_fresh_session(
                    &mut tui,
                    &mut app_server,
                    FreshSessionStart::PreserveCurrentView(None),
                    /*initial_user_message*/ None,
                    /*new_thread_name*/ Some("Add User".to_string()),
                )
                .await;

                let thread_id = app
                    .chat_widget
                    .thread_id()
                    .expect("fresh session should have a thread id");
                assert!(app.threads.overview.blank_sessions.contains_key(&thread_id));
                assert_eq!(app.chat_widget.thread_name(), Some("Add User".to_string()));
                assert!(
                    requests
                        .lock()
                        .expect("request recorder lock")
                        .iter()
                        .any(|request| request.method == "thread/name/set"),
                    "fresh session should be named through the app server"
                );
                let thread = app_server
                    .thread_read(thread_id, /*include_turns*/ false)
                    .await?;
                assert_eq!(thread.name.as_deref(), Some("Add User"));
                // Deliver the metadata notification that populates Command Center.
                app.track_agents_overview_notification(&ServerNotification::ThreadStarted(
                    codex_app_server_protocol::ThreadStartedNotification { thread: thread.clone() },
                ));
                let retained_thread = ThreadId::new();
                let mut retained = thread.clone();
                retained.id = retained_thread.to_string();
                retained.name = Some("Other conversation".to_string());
                app.threads.overview.threads.insert(retained_thread, Some(retained));

                app.chat_widget.insert_str("unsent draft");
                app.agents_overview.pending_usage = Some((thread_id, uuid::Uuid::new_v4()));
                app.agents_overview.usage_disabled = true;
                let cwd = tempdir()?;
                let mut settings = app.backend_settings();
                settings.config.cwd = cwd.path().to_path_buf().abs();
                let other = crate::start_embedded_app_server_for_picker(&settings.config).await?;
                let destination = other.backend_id();
                let source = app_server.backend_id();
                app.bind_test_backend(app_server.backend_id());
                let mut backends = crate::app::backend_sessions::BackendSessions::from_initial(
                    app_server,
                    vec![other],
                );
                backends.settings.insert(destination, settings);
                backends.set_preference_key(source, "local");
                backends.set_preference_key(destination, "remote.work");
                assert_eq!(app.other_new_session_backend(&backends).await, None);
                app.handle_event(
                    &mut tui,
                    backends.session_at_mut(backends.registered_slot(app.selected_backend_id())),
                    AppEvent::ChooseNewSessionCheckout { name: None },
                ).await?;
                assert!(render_bottom_popup(&app.chat_widget, /*width*/ 80).contains("Use current Git worktree"));
                app.chat_widget.handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
                assert_eq!(app.current_displayed_thread_id(), Some(thread_id));
                assert_eq!(recorded_params(&requests, "thread/start").len(), 1);
                let preference_path = app.local_settings.user_config_path.clone();
                let saved_defaults = || -> Result<std::collections::BTreeMap<String, std::collections::BTreeMap<String, String>>> {
                    let saved: toml::Value =
                        toml::from_str(&std::fs::read_to_string(&preference_path)?)?;
                    Ok(saved["tui"]["default_hosts"].clone().try_into()?)
                };
                assert!(app.backend_draft().is_some());
                let stale_request = uuid::Uuid::new_v4();
                app.agents_overview.active_refresh = Some((stale_request, source));
                app.start_new_session_on_other_backend(
                    &mut tui,
                    &mut backends,
                    destination,
                    crate::app::backend_selection::NewBackendSession::CarryDraft,
                )
                .await
                .expect("switch the named conversation with its draft");
                // The source's response may already be queued when the switch succeeds.
                app.apply_agents_overview_thread_refresh(
                    backends.session_at(backends.registered_slot(source)),
                    stale_request,
                    Ok(crate::app_event::AgentsOverviewThreadRefresh {
                        cleared_unread: Vec::new(),
                        threads: [(thread_id, Some((thread, false, None)))].into(),
                        last_messages: Default::default(),
                        recent_seed_complete: true,
                        discovery: None,
                        pinned_thread_ids: None,
                    }),
                );
                assert_eq!(app.selected_backend_id(), destination);
                expected_defaults.get_mut(&project_key).unwrap().insert(
                    "chatgpt:user-a".to_string(), "remote.work".to_string(),
                );
                assert_eq!(saved_defaults()?, expected_defaults);
                assert_eq!(app.local_settings.tui.default_hosts, expected_defaults);
                write_user("user-b");
                assert_eq!(app.other_new_session_backend(&backends).await, Some(source));
                write_user("user-a");
                assert_eq!(app.other_new_session_backend(&backends).await, None);

                assert_eq!(app.agents_overview.pending_usage, None);
                assert!(!app.agents_overview.usage_disabled);
                assert_eq!(app.config.cwd.as_path(), cwd.path());
                assert_eq!(app.chat_widget.thread_name().as_deref(), Some("Add User"));
                assert_eq!(app.chat_widget.composer_text_with_pending(), "unsent draft");
                let destination_thread = app.chat_widget.thread_id().expect("destination thread");
                assert_ne!(destination_thread, thread_id);
                let view = app.agents_overview_view(
                    app.threads.overview.threads.values().flatten().cloned().collect(),
                    /*selected_thread_id*/ None,
                );
                assert_eq!(view.thread_ids(), vec![retained_thread]);
                insta::assert_debug_snapshot!(view.thread_ids().into_iter().map(|id| {
                    app.threads.overview.threads[&id].as_ref().unwrap().name.as_deref().unwrap()
                }).collect::<Vec<_>>(), @r#"
                [
                    "Other conversation",
                ]
                "#);
                assert!(!app.threads.overview.blank_sessions.contains_key(&thread_id));
                assert!(!app.threads.input_states.contains_key(&app.thread_view_key(thread_id)));
                assert!(!app.threads.thread_event_channels.contains_key(&thread_id));
                assert_eq!(
                    recorded_params(&requests, "thread/unsubscribe"),
                    vec![serde_json::json!({"threadId": thread_id.to_string()})]
                );
                app.start_new_session_on_other_backend(
                    &mut tui,
                    &mut backends,
                    source,
                    crate::app::backend_selection::NewBackendSession::CarryDraft,
                )
                .await
                .expect("switch back with the draft");
                assert_eq!(app.selected_backend_id(), source);
                expected_defaults.get_mut(&project_key).unwrap().insert(
                    "chatgpt:user-a".to_string(), "local".to_string(),
                );
                assert_eq!(saved_defaults()?, expected_defaults);

                assert_eq!(app.chat_widget.composer_text_with_pending(), "unsent draft");
                assert!(
                    !app.threads.overview.blank_sessions
                        .contains_key(&destination_thread)
                );
                assert!(
                    !app.threads.input_states
                        .contains_key(&app.thread_view_key(destination_thread))
                );
                assert!(!app.threads.thread_event_channels.contains_key(&destination_thread));
                tui.pause_events();
                let blank = app.current_displayed_thread_id().expect("source draft");
                app.chat_widget.set_service_tier(Some("flex".into()));
                app.sync_active_thread_service_tier_to_cached_session().await;
                // An automatic fresh session may use another connection without changing
                // the user's last explicit choice.
                app.start_new_session_on_other_backend(
                    &mut tui,
                    &mut backends,
                    destination,
                    crate::app::backend_selection::NewBackendSession::Fresh { name: None },
                )
                .await
                .expect("start without an explicit default change");
                assert_eq!(
                    app.threads.overview.blank_sessions[&blank].session.service_tier.as_deref(),
                    Some("flex"),
                );
                assert_eq!(saved_defaults()?, expected_defaults);
                assert_eq!(app.local_settings.tui.default_hosts, expected_defaults);
                assert_eq!(app.new_thread_host_preference().await, Some("local"));
                backends.shutdown().await?;
                proxy.await??;
                Ok(())
            })
        })?
        .join()
        .expect("named fresh session test thread")
}

#[test]
fn session_lifecycle_avoids_redundant_subagent_metadata_reads() -> Result<()> {
    const TEST_STACK_SIZE_BYTES: usize = 16 * 1024 * 1024;

    std::thread::Builder::new()
        .name("tui-session-lifecycle-requests".to_string())
        .stack_size(TEST_STACK_SIZE_BYTES)
        .spawn(|| {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            runtime.block_on(async {
                let (mut app, mut app_event_rx, _op_rx) = make_test_app_with_channels().await;
                let codex_home = tempdir()?;
                app.config.codex_home = codex_home.path().to_path_buf().abs();
                app.config.sqlite =
                    codex_state::SqliteConfig::new_for_testing(codex_home.path().abs());
                let root_timestamp = "2026-01-01T00-00-00";
                let root_thread_id = ThreadId::from_string(
                    &create_fake_rollout(
                        codex_home.path(),
                        root_timestamp,
                        "2026-01-01T00:00:00Z",
                        "Saved user message",
                        Some(app.config.model_provider_id.as_str()),
                        /*git_info*/ None,
                    )
                    .expect("create root rollout"),
                )?;
                let child_thread_id = ThreadId::from_string(
                    &create_fake_parented_rollout_with_source(
                        codex_home.path(),
                        "2026-01-01T00-00-01",
                        "2026-01-01T00:00:01Z",
                        "Saved child message",
                        Some(app.config.model_provider_id.as_str()),
                        /*git_info*/ None,
                        RolloutSessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                            parent_thread_id: root_thread_id,
                            depth: 1,
                            agent_path: Some(
                                AgentPath::try_from("/root/worker").expect("valid agent path"),
                            ),
                            agent_nickname: Some("worker".to_string()),
                            agent_role: Some("worker".to_string()),
                        }),
                        root_thread_id.into(),
                        root_thread_id,
                    )
                    .expect("create child rollout"),
                )?;
                let root_rollout_path = rollout_path(
                    codex_home.path(),
                    root_timestamp,
                    &root_thread_id.to_string(),
                );
                let (started_tx, started_rx) = oneshot::channel();
                let (release_tx, release_rx) = oneshot::channel();
                let (mut app_server, requests, proxy) = start_recording_app_server(
                    &app.config,
                    Some((root_thread_id, started_tx, release_rx)),
                    Some("Failed Fork"),
                )
                .await?;
                let backend_id = app_server.backend_id();
                let root = app_server
                    .resume_thread(
                        &app.local_settings,
                        app.config.clone(),
                        root_thread_id,
                        app.resume_model_settings(&app.config),
                    )
                    .await?;
                app.enqueue_primary_thread_session(root.session, root.turns)
                    .await?;
                app_server
                    .resume_thread(
                        &app.local_settings,
                        app.config.clone(),
                        child_thread_id,
                        app.resume_model_settings(&app.config),
                    )
                    .await?;
                let mut tui = crate::tui::test_support::make_test_tui()?;
                take_backfill_counts(&requests);

                let control = Box::pin(app.handle_event(
                    &mut tui,
                    &mut app_server,
                    AppEvent::ForkCurrentSession {
                        name: Some("Add User Fork".to_string()),
                    },
                ))
                .await?;

                assert!(matches!(control, AppRunControl::Continue));
                assert_ne!(app.chat_widget.thread_id(), Some(root_thread_id));
                let named_fork_id = app
                    .chat_widget
                    .thread_id()
                    .expect("named fork should have a thread id");
                assert_eq!(
                    app.chat_widget.thread_name(),
                    Some("Add User Fork".to_string())
                );
                // Forking may read the source metadata once when the response includes its parent
                // id. It must not scan or backfill loaded threads for the newly created fork.
                assert!(matches!(take_backfill_counts(&requests), (0, 0) | (0, 1)));
                let named_fork = app_server
                    .thread_read(named_fork_id, /*include_turns*/ false)
                    .await?;
                assert_eq!(named_fork.name.as_deref(), Some("Add User Fork"));
                take_backfill_counts(&requests);

                let control = Box::pin(app.handle_event(
                    &mut tui,
                    &mut app_server,
                    AppEvent::ForkCurrentSession {
                        name: Some("Failed Fork".to_string()),
                    },
                ))
                .await?;

                assert!(matches!(control, AppRunControl::Continue));
                assert_ne!(app.chat_widget.thread_id(), Some(named_fork_id));
                let name_error = std::iter::from_fn(|| app_event_rx.try_recv().ok())
                    .find_map(|event| match event {
                        AppEvent::InsertHistoryCell(cell) => {
                            let rendered =
                                lines_to_single_string(&cell.display_lines(/*width*/ 80));
                            rendered
                                .contains("Failed to name the forked session")
                                .then_some(rendered)
                        }
                        _ => None,
                    })
                    .expect("fork naming error history cell");
                insta::assert_snapshot!(
                    name_error,
                    @"■ Failed to name the forked session: thread/name/set failed in TUI"
                );
                assert!(matches!(take_backfill_counts(&requests), (0, 0) | (0, 1)));

                app.start_fresh_session(
                    &mut tui,
                    &mut app_server,
                    FreshSessionStart::PreserveCurrentView(None),
                    /*initial_user_message*/ None,
                    /*new_thread_name*/ None,
                )
                .await;

                assert_ne!(app.chat_widget.thread_id(), Some(root_thread_id));
                assert_eq!(take_backfill_counts(&requests), (0, 0));

                let loaded_threads = app_server
                    .thread_loaded_list(ThreadLoadedListParams {
                        cursor: None,
                        limit: None,
                    })
                    .await?
                    .data;
                let expected_reads = loaded_threads
                    .iter()
                    .filter(|thread_id| *thread_id != &root_thread_id.to_string())
                    .count();
                assert!(loaded_threads.contains(&child_thread_id.to_string()));
                take_backfill_counts(&requests);
                crate::legacy_core::config::set_project_trust_level(
                    app.config.codex_home.as_path(),
                    app.config.cwd.as_path(),
                    codex_protocol::config_types::TrustLevel::Trusted,
                )
                .map_err(std::io::Error::other)?;
                app.harness_overrides.cwd = Some(app.config.cwd.to_path_buf());

                let control = app
                    .resume_target_session(
                        &mut tui,
                        &mut app_server,
                        crate::resume_picker::SessionTarget {
                            backend_id,
                            path: Some(root_rollout_path),
                            thread_id: root_thread_id,
                            cwd: None,
                            history_mode: None,
                        },
                    )
                    .await?;

                assert!(matches!(control, AppRunControl::Continue));
                assert_eq!(app.chat_widget.thread_id(), Some(root_thread_id));
                assert_eq!(app.thread_backend_id(child_thread_id), Some(backend_id));
                // Include the selected root’s receipt as well as the loaded child metadata.
                assert_eq!(take_backfill_counts(&requests), (1, expected_reads + 1));
                assert_eq!(
                    app.agents().get(&child_thread_id),
                    Some(&AgentPickerThreadEntry {
                        agent_nickname: Some("worker".to_string()),
                        agent_role: Some("worker".to_string()),
                        agent_path: Some("/root/worker".to_string()),
                        is_running: false,
                        is_closed: false,
                    })
                );

                let child_store = Arc::clone(
                    &app.threads
                        .thread_event_channels
                        .entry(child_thread_id)
                        .or_insert_with(|| ThreadEventChannel::new(/*capacity*/ 1))
                        .store,
                );
                let child_store_guard = child_store.lock().await;
                futures::FutureExt::now_or_never(app.open_agent_picker(&mut app_server))
                    .expect("opening the agent picker waited for the app server");
                drop(child_store_guard);
                insta::assert_snapshot!(
                    render_bottom_popup(&app.chat_widget, /*width*/ 80)
                        .replace(&root_thread_id.to_string(), "[root]")
                        .replace(&child_thread_id.to_string(), "[child]"),
                    @r###"
                      Subagents
                      Select an agent to watch. ⌥← previous, ⌥→ next.


                    › 1. • Main [default] (current)  [root]
                      2. • /root/worker              [child]

                      enter select · esc back
                    "###
                );
                assert_eq!(take_backfill_counts(&requests), (0, 0));
                tokio::time::timeout(Duration::from_secs(5), started_rx).await??;
                app.chat_widget
                    .handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
                futures::FutureExt::now_or_never(app.open_agent_picker(&mut app_server))
                    .expect("reopening the agent picker waited for the app server");
                assert_eq!(
                    requests
                        .lock()
                        .expect("request recorder lock")
                        .iter()
                        .filter(|request| request.method == "thread/list")
                        .count(),
                    1
                );
                app.chat_widget
                    .handle_key_event(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
                app.chat_widget.handle_server_request(
                    exec_approval_request(
                        root_thread_id,
                        "turn",
                        "item",
                        /*approval_id*/ None,
                    ),
                    /*replay_kind*/ None,
                );
                app.agents_mut().mark_stopped(child_thread_id);
                release_tx.send(()).expect("release blocked thread list");
                let discovered_thread_id = ThreadId::new();
                let mut completion = tokio::time::timeout(Duration::from_secs(5), async {
                    loop {
                        let event = app_event_rx.recv().await.expect("app event channel");
                        if matches!(event, AppEvent::AgentPickerThreadsLoaded { .. }) {
                            break event;
                        }
                    }
                })
                .await?;
                if let AppEvent::AgentPickerThreadsLoaded {
                    result: Ok(refresh),
                    ..
                } = &mut completion
                {
                    let child = refresh
                        .threads
                        .iter_mut()
                        .find(|thread| thread.id == child_thread_id.to_string())
                        .expect("root-scoped response includes the cached child");
                    let mut discovered = child.clone();
                    discovered.id = discovered_thread_id.to_string();
                    discovered.can_accept_direct_input = None;
                    child.status = ThreadStatus::Active {
                        active_flags: Vec::new(),
                    };
                    refresh.threads.push(discovered);
                }
                Box::pin(app.handle_event(&mut tui, &mut app_server, completion)).await?;
                assert_eq!(
                    app.agents()
                        .ordered_threads()
                        .last()
                        .map(|(thread_id, _)| *thread_id),
                    Some(discovered_thread_id)
                );
                assert!(!app.agents().is_parent_owned(discovered_thread_id));
                assert_eq!(
                    app.chat_widget.selected_index_for_present_view(
                        super::super::agent_picker::AGENT_PICKER_VIEW_ID
                    ),
                    Some(1)
                );
                assert!(render_bottom_popup(&app.chat_widget, /*width*/ 80).contains("echo hello"));
                assert!(
                    app.agents()
                        .get(&child_thread_id)
                        .is_some_and(|entry| !entry.is_running)
                );
                app_server.shutdown().await?;
                proxy.await??;
                Ok(())
            })
        })?
        .join()
        .expect("session lifecycle request test thread")
}

#[path = "new_session_tests.rs"]
mod new_session_tests;
#[path = "startup_defaults_tests.rs"]
mod startup_defaults_tests;

#[tokio::test]
async fn external_writer_escape_preserves_snapshot_and_explicit_quits() -> Result<()> {
    let endpoint = crate::resolve_remote_addr("ws://127.0.0.1:4500")?;
    for target in [
        AppServerTarget::LocalDaemon {
            allow_embedded_fallback: true,
            endpoint: endpoint.clone(),
        },
        AppServerTarget::Remote { endpoint },
    ] {
        let (mut app, _codex_home) = make_history_test_app().await?;
        crate::app::test_support::use_modal_agents_overview(&mut app);
        let thread_id =
            create_history_rollout(&app.config, ThreadHistoryMode::Legacy, "owned elsewhere")?;
        let (mut server, requests, proxy) = start_recording_app_server(
            &app.config,
            /*blocked_thread_list*/ None,
            /*failed_thread_name*/ None,
        )
        .await?;
        app.app_server_target = target;
        app.bind_thread_view(Some(thread_id));
        app.bind_task_root(thread_id);
        app.ensure_thread_channel(thread_id).mark_external_writer();
        app.chat_widget.show_external_writer_thread();
        app.chat_widget.insert_str("Retained draft");
        let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
        app.app_event_tx = AppEventSender::new(tx);
        let mut tui = crate::tui::test_support::make_test_tui()?;
        for key in [
            KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Char('Q'), KeyModifiers::SHIFT),
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
        ] {
            app.handle_key_event(&mut tui, &mut server, key).await;
            assert_matches!(events.try_recv(), Ok(AppEvent::Exit(ExitMode::Immediate)));
        }
        app.handle_key_event(
            &mut tui,
            &mut server,
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        )
        .await;
        assert!(app.chat_widget.has_active_view());
        loop {
            let event = tokio::time::timeout(Duration::from_secs(/*secs*/ 5), events.recv())
                .await?
                .expect("command center refresh");
            let refreshed = matches!(&event, AppEvent::AgentsOverviewThreadsLoaded { .. });
            Box::pin(app.handle_event(&mut tui, &mut server, event)).await?;
            if refreshed {
                break;
            }
        }
        assert_matches!(
            Box::pin(app.handle_event(
                &mut tui,
                &mut server,
                AppEvent::SelectAgentsOverviewThread { thread_id },
            ))
            .await?,
            AppRunControl::Continue
        );
        assert!(!app.chat_widget.has_active_view());
        assert_eq!(app.active_thread_id(), Some(thread_id));
        assert!(app.chat_widget.is_external_writer_view());
        assert_eq!(
            app.chat_widget.composer_text_with_pending(),
            "Retained draft"
        );
        assert_eq!(
            app.threads.thread_event_channels[&thread_id].attachment(),
            ThreadEventAttachment::ExternalWriter
        );
        assert!(requests.lock().unwrap().iter().all(|request| matches!(
            request.method.as_str(),
            "thread/read" | "thread/list" | "thread/loaded/list" | "thread/turns/list"
        )));
        server.shutdown().await?;
        proxy.await??;
    }
    Ok(())
}

#[tokio::test]
async fn command_center_read_only_open_requests_and_failure_preservation() -> Result<()> {
    for (history_capabilities, saved_turn_count) in [
        (HistoryCapabilities::Current, 0usize),
        (HistoryCapabilities::ReadAfterResumeFails, 0),
        (HistoryCapabilities::ItemsListFails, 6),
        (HistoryCapabilities::ItemsListFails, 101),
        (HistoryCapabilities::ItemsAndSummaryTurnsFail, 6),
    ] {
        let (mut app, _codex_home) = Box::pin(make_history_test_app()).await?;
        std::fs::write(
            app.config.codex_home.join("config.toml"),
            "[tui]\nresume_cwd = \"current\"\n",
        )?;
        for cwd in [test_path_buf("/"), app.config.cwd.to_path_buf()] {
            crate::legacy_core::config::set_project_trust_level(
                app.config.codex_home.as_path(),
                &cwd,
                codex_protocol::config_types::TrustLevel::Trusted,
            )
            .map_err(std::io::Error::other)?;
        }
        let history_mode = if matches!(
            history_capabilities,
            HistoryCapabilities::ItemsListFails | HistoryCapabilities::ItemsAndSummaryTurnsFail
        ) {
            ThreadHistoryMode::Paginated
        } else {
            ThreadHistoryMode::Legacy
        };
        let thread_id = create_history_rollout(&app.config, history_mode, "Locked task")?;
        if history_mode == ThreadHistoryMode::Paginated {
            let path = rollout_path(
                app.config.codex_home.as_path(),
                "2026-01-02T00-00-00",
                &thread_id.to_string(),
            );
            let mut contents = std::fs::read_to_string(&path)?;
            for index in 0..saved_turn_count {
                let first_ordinal = contents.lines().count();
                let events = [
                    EventMsg::TurnStarted(TurnStartedEvent {
                        turn_attribution: None,
                        turn_id: format!("saved-turn-{index}"),
                        client_turn_id: None,
                        root_turn_id: None,
                        trace_id: None,
                        started_at: None,
                        model_context_window: None,
                        collaboration_mode_kind: Default::default(),
                    }),
                    EventMsg::ItemCompleted(ItemCompletedEvent {
                        content_token_count: None,
                        thread_id,
                        turn_id: format!("saved-turn-{index}"),
                        item: TurnItem::UserMessage(UserMessageItem::new(&[CoreUserInput::Text {
                            text: "Locked task".to_string(),
                            text_elements: Vec::new(),
                        }])),
                        started_at_ms: None,
                        completed_at_ms: 0,
                    }),
                    EventMsg::ItemCompleted(ItemCompletedEvent {
                        content_token_count: None,
                        thread_id,
                        turn_id: format!("saved-turn-{index}"),
                        item: TurnItem::AgentMessage(AgentMessageItem {
                            file_environment: None,
                            moderation: None,
                            id: format!("saved-answer-{index}"),
                            content: vec![AgentMessageContent::Text {
                                text: "Saved final answer".to_string(),
                            }],
                            phase: Some(codex_protocol::models::MessagePhase::FinalAnswer),
                            memory_citation: None,
                            delivery: None,
                            questions: None,
                            content_format: None,
                            rendering: None,
                        }),
                        started_at_ms: None,
                        completed_at_ms: 0,
                    }),
                ];
                for (offset, event) in events.into_iter().enumerate() {
                    let record = serde_json::json!({
                        "timestamp": "2026-01-02T00:00:00Z",
                        "ordinal": first_ordinal + offset,
                        "type": "event_msg",
                        "payload": event,
                    });
                    contents.push_str(&format!("{record}\n"));
                }
            }
            std::fs::write(path, contents)?;
        }
        let mut owner = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
        Box::pin(owner.resume_thread(
            &app.local_settings,
            app.config.clone(),
            thread_id,
            crate::app_server_session::ResumeModelSettings::PreserveExistingThread,
        ))
        .await?;
        let (mut server, requests, proxy) = start_recording_app_server_with_history(
            &app.config,
            history_capabilities,
            /*blocked_thread_list*/ None,
            /*failed_thread_name*/ None,
            crate::app_server_session::ThreadParamsMode::Embedded,
            LoaderOverrides::default(),
        )
        .await?;
        app.app_server_target = AppServerTarget::LocalDaemon {
            allow_embedded_fallback: true,
            endpoint: crate::resolve_remote_addr("ws://127.0.0.1:4500")?,
        };
        let current = Box::pin(server.start_thread(&app.config)).await?;
        let current_id = current.session.thread_id;
        app.enqueue_primary_thread_session(current.session, current.turns)
            .await?;
        let mut thread = owner
            .thread_read(thread_id, /*include_turns*/ false)
            .await?;
        // Keep the age label stable while the server exercises failure recovery.
        thread.updated_at = chrono::Utc::now().timestamp() - 7 * 24 * 60 * 60;
        let mut view = app.agents_overview_view(vec![thread], Some(thread_id));
        view.handle_paste("Keep this draft".into());
        app.chat_widget.show_bottom_pane_view(Box::new(view));
        let before = render_bottom_popup(&app.chat_widget, /*width*/ 96);
        requests.lock().unwrap().clear();
        let mut tui = crate::tui::test_support::make_test_tui()?;
        let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
        app.app_event_tx = AppEventSender::new(tx);

        app.runtime_approval_policy_override = Some(RuntimeApprovalPolicyOverride::Restored(
            AskForApproval::Never,
        ));
        app.runtime_permission_profile_override = Some(
            RuntimePermissionProfileOverride::from_restored_config(&app.config),
        );
        Box::pin(app.select_agents_overview_thread(&mut tui, &mut server, thread_id)).await?;
        assert_eq!(recorded_params(&requests, "thread/resume").len(), 1);
        assert!(recorded_params(&requests, "turn/start").is_empty());
        if matches!(
            history_capabilities,
            HistoryCapabilities::ReadAfterResumeFails
                | HistoryCapabilities::ItemsAndSummaryTurnsFail
        ) {
            let error = render_bottom_popup(&app.chat_widget, /*width*/ 96);
            insta::allow_duplicates! {
                insta::assert_snapshot!(error, @"
                  Unable to complete action
                  Couldn't load this conversation. Please try again.


                › 1. Return to command center

                  enter select · esc back
                ");
            }
            assert_eq!(app.current_displayed_thread_id(), Some(current_id));
            assert!(recorded_params(&requests, "thread/unsubscribe").is_empty());
            app.chat_widget.handle_key_event(KeyCode::Esc.into());
            assert_eq!(render_bottom_popup(&app.chat_widget, /*width*/ 96), before);
        } else {
            assert_eq!(app.current_displayed_thread_id(), Some(thread_id));
            assert!(app.chat_widget.is_external_writer_view());
            assert_eq!(
                (
                    app.runtime_approval_policy_override,
                    app.runtime_permission_profile_override.as_ref()
                ),
                (None, None)
            );
            assert_eq!(
                app.threads.thread_event_channels[&thread_id].attachment(),
                ThreadEventAttachment::ExternalWriter
            );
            let turns = app.threads.thread_event_channels[&thread_id]
                .store
                .lock()
                .await
                .snapshot()
                .turns;
            assert!(serde_json::to_string(&turns)?.contains("Locked task"));
            if history_capabilities == HistoryCapabilities::ItemsListFails {
                let notice = std::iter::from_fn(|| events.try_recv().ok())
                    .filter_map(|event| match event {
                        AppEvent::InsertHistoryCell(cell) => {
                            Some(lines_to_single_string(&cell.display_lines(/*width*/ 200)))
                        }
                        _ => None,
                    })
                    .find(|message| message.contains("Showing up to 100 recent prompts"))
                    .expect("summary history notice");
                insta::allow_duplicates! {
                    insta::assert_snapshot!(notice, @"• Showing up to 100 recent prompts and final replies. Intermediate messages and tool activity are unavailable.");
                }
                assert!(serde_json::to_string(&turns)?.contains("Saved final answer"));
                assert!(!recorded_params(&requests, "thread/items/list").is_empty());
                assert_eq!(
                    turns.iter().map(|turn| turn.id.clone()).collect::<Vec<_>>(),
                    (saved_turn_count.saturating_sub(100)..saved_turn_count)
                        .map(|index| format!("saved-turn-{index}"))
                        .collect::<Vec<_>>()
                );
                assert_eq!(
                    recorded_params(&requests, "thread/turns/list")
                        .into_iter()
                        .filter(|params| params["itemsView"] == "summary")
                        .count(),
                    1
                );
                assert!(
                    recorded_params(&requests, "thread/read")
                        .iter()
                        .all(|params| !params["includeTurns"].as_bool().unwrap_or(false))
                );
                assert!(!server.has_older_history(thread_id));
            }
        }
        owner.shutdown().await?;
        server.shutdown().await?;
        proxy.await??;
    }
    Ok(())
}

#[path = "backend_ownership_tests.rs"]
mod backend_ownership_tests;

#[tokio::test]
async fn provider_error_preserves_partial_history_notice() -> Result<()> {
    for reopen_via_overview in [false, true] {
        let (mut app, _home) = Box::pin(make_history_test_app()).await?;
        std::fs::write(
            app.config.codex_home.join("config.toml"),
            "[tui]\nresume_cwd = 'current'\n",
        )?;
        for cwd in [test_path_buf("/"), app.config.cwd.to_path_buf()] {
            crate::legacy_core::config::set_project_trust_level(
                app.config.codex_home.as_path(),
                &cwd,
                codex_protocol::config_types::TrustLevel::Trusted,
            )
            .map_err(std::io::Error::other)?;
        }
        let mut saved_config = app.config.clone();
        saved_config.model_provider_id = "missing_provider".into();
        let thread_id = create_history_rollout(
            &saved_config,
            ThreadHistoryMode::Paginated,
            "Saved provider chat",
        )?;
        let (mut server, requests, proxy) = start_recording_app_server_with_history(
            &app.config,
            HistoryCapabilities::ItemsListFails,
            /*blocked_thread_list*/ None,
            /*failed_thread_name*/ None,
            crate::app_server_session::ThreadParamsMode::Embedded,
            LoaderOverrides::default(),
        )
        .await?;
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        app.app_event_tx = AppEventSender::new(sender);
        let mut tui = crate::tui::test_support::make_test_tui()?;
        if reopen_via_overview {
            Box::pin(app.select_agents_overview_thread(&mut tui, &mut server, thread_id)).await?;
        } else {
            let target = SessionTarget {
                backend_id: server.backend_id(),
                path: None,
                thread_id,
                cwd: None,
                history_mode: Some(ThreadHistoryMode::Paginated),
            };
            Box::pin(app.resume_target_session(&mut tui, &mut server, target)).await?;
        }
        assert!(app.chat_widget.has_provider_error());
        let notice = std::iter::from_fn(|| events.try_recv().ok())
            .filter_map(|event| match event {
                AppEvent::InsertHistoryCell(cell) => {
                    Some(lines_to_single_string(&cell.display_lines(/*width*/ 200)))
                }
                _ => None,
            })
            .find(|message| message.contains("Showing up to 100 recent prompts"))
            .expect("provider error should preserve the partial-history notice");
        insta::allow_duplicates! {
            insta::assert_snapshot!(notice, @"• Showing up to 100 recent prompts and final replies. Intermediate messages and tool activity are unavailable.");
        }
        assert!(
            recorded_params(&requests, "thread/turns/list")
                .iter()
                .any(|params| params["itemsView"] == "summary")
        );
        server.shutdown().await?;
        proxy.await??;
    }
    Ok(())
}

#[tokio::test]
async fn snapshot_thread_switch_discards_queued_previous_history() -> Result<()> {
    let (mut app, mut events, _op_rx) = make_test_app_with_channels().await;
    app.transcript_cells = vec![plain_line_cell("Previous thread transcript")];
    app.chat_widget
        .add_plain_history_lines(vec![Line::from("Previous queued history")]);
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let mut app_server = crate::start_embedded_app_server_for_picker(&app.config).await?;
    let next_thread_id = ThreadId::new();
    app.render_thread_snapshot(
        &mut tui,
        &mut app_server,
        next_thread_id,
        ThreadEventSnapshot {
            delegated_turns: Vec::new(),
            session: Some(test_thread_session(
                next_thread_id,
                test_path_buf("/tmp/next"),
            )),
            turns: vec![test_turn(
                "next-turn",
                TurnStatus::Completed,
                vec![ThreadItemPayload::UserMessage {
                    id: "next-user".to_string(),
                    client_id: None,
                    content: vec![AppServerUserInput::Text {
                        text: "Next thread prompt".to_string(),
                        text_elements: Vec::new(),
                    }],
                }],
            )],
            events: Vec::new(),
            active_reasoning_item: None,
            input_state: None,
        },
        /*resume_restored_queue*/ false,
    )
    .await?;
    assert_ne!(app.pending_thread_switch_resets, 0);
    while let Ok(event) = events.try_recv() {
        app.handle_event(&mut tui, &mut app_server, event).await?;
    }
    assert_eq!(app.pending_thread_switch_resets, 0);
    let rendered = app
        .render_transcript_lines_for_reflow(/*width*/ 80)
        .lines
        .iter()
        .map(rendered_line_text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!rendered.contains("Previous thread transcript"));
    assert!(!rendered.contains("Previous queued history"));
    assert!(rendered.contains("Next thread prompt"));
    app_server.shutdown().await?;
    Ok(())
}
