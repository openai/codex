//! Session notifications, including transient MCP progress and queued turn input.

use super::*;
use codex_protocol::protocol::McpToolCallProgressEvent;
use futures::FutureExt;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn stalled_consumer_limits_mcp_progress_but_still_receives_required_events() {
    let (session, turn, rx) = make_session_and_context_with_rx().await;
    for i in 0..MCP_PROGRESS_BACKLOG_LIMIT * 2 {
        session
            .send_event(
                &turn,
                EventMsg::McpToolCallProgress(McpToolCallProgressEvent {
                    call_id: "query".into(),
                    turn_id: turn.sub_id.clone(),
                    message: i.to_string(),
                }),
            )
            .await;
    }
    session.send_event(&turn, EventMsg::ShutdownComplete).await;

    assert_eq!(rx.len(), MCP_PROGRESS_BACKLOG_LIMIT + 1);
    for _ in 0..MCP_PROGRESS_BACKLOG_LIMIT {
        assert!(matches!(
            rx.try_recv().expect("queued progress").msg,
            EventMsg::McpToolCallProgress(_)
        ));
    }
    assert!(matches!(
        rx.try_recv().expect("shutdown").msg,
        EventMsg::ShutdownComplete
    ));
}

#[tokio::test]
async fn forwarded_mcp_progress_uses_the_parent_turn_while_history_is_busy() {
    let (mut session, turn, rx) = make_session_and_context_with_rx().await;
    Arc::get_mut(&mut session)
        .expect("unique session")
        .realtime_history = Some(tokio::sync::Mutex::new(Default::default()));
    let _writing = session
        .realtime_history
        .as_ref()
        .expect("history enabled")
        .try_lock()
        .expect("fresh history");
    let progress = McpToolCallProgressEvent {
        call_id: "query-1".into(),
        turn_id: "review-delegate".into(),
        message: "Scanning".into(),
    };
    session
        .send_event(&turn, EventMsg::McpToolCallProgress(progress.clone()))
        .now_or_never()
        .expect("progress should bypass history");
    let event = rx.try_recv().expect("forwarded progress");
    assert_eq!(event.id, turn.sub_id);
    let EventMsg::McpToolCallProgress(forwarded) = event.msg else {
        panic!("expected MCP progress");
    };
    assert_eq!(
        forwarded,
        McpToolCallProgressEvent {
            turn_id: turn.sub_id.clone(),
            ..progress
        }
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn task_finish_preserves_notification_budget_and_queued_user_input() {
    let (session, turn, _rx) = make_session_and_context_with_rx().await;
    session
        .spawn_task(
            Arc::clone(&turn),
            Vec::new(),
            NeverEndingTask {
                kind: TaskKind::Regular,
                listen_to_cancellation_token: false,
            },
        )
        .await;
    let text = "notification diagnostic line\n".repeat(500);
    let notification = |text| ResponseItem::CustomToolCallOutput {
        id: None,
        call_id: "call-a".to_string(),
        name: Some("exec".to_string()),
        output: FunctionCallOutputPayload::from_text(text),
        internal_chat_message_metadata_passthrough: None,
    };
    session
        .inject_if_running(vec![ResponseItemEnvelope {
            item: notification(text.clone()),
            metadata: Some(CodexHarnessMetadata {
                history_truncation_token_limit: Some(120),
                ..Default::default()
            }),
        }])
        .await
        .unwrap();
    let user_input = vec![ResolvedUserInput::text(
        "keep this queued user input".to_string(),
    )];
    assert!(matches!(
        submit_steer_only(&session, user_input.clone(), &turn.sub_id).await,
        TurnInputSubmission::Steered { .. }
    ));
    let mut current = turn.initial_settings.as_ref().clone();
    Arc::make_mut(&mut current.model_info).truncation_policy =
        codex_protocol::openai_models::TruncationPolicyConfig::tokens(/*limit*/ 400);
    turn.next_step_settings.store(Arc::new(current));

    // Stall recording the first batch, then inject while finalization is in progress.
    let state = session.state.lock().await;
    let finish = session.on_task_finished(Arc::clone(&turn), /*task_result*/ Ok(None));
    let late = vec![notification("late notification".to_string())];
    tokio::join!(finish, async {
        while session
            .active_turn
            .lock()
            .await
            .as_ref()
            .expect("turn remains active while final recording is blocked")
            .finishing
            .is_none()
        {
            tokio::task::yield_now().await;
        }
        // Admission is closed even if recording has not yet reached the history lock.
        let notice = vec![notification("producer still running".to_string())];
        assert_eq!(session.inject_if_running(notice.clone()).await, Err(notice));
        let inject = session.inject_client_response_items(late.clone(), &turn);
        tokio::pin!(inject);
        assert!(futures::poll!(inject.as_mut()).is_pending());
        drop(state);
        inject.await.unwrap();
    });

    let expected = vec![
        notification(codex_utils_output_truncation::truncate_text(
            &text,
            codex_utils_output_truncation::TruncationPolicy::Tokens(120),
        )),
        session.response_item_from_user_input(&user_input),
        late[0].clone(),
    ];
    let history = session.clone_history().await;
    assert_eq!(
        strip_response_item_ids(&strip_metadata_from_items(&raw_history_items(&history))),
        strip_response_item_ids(&strip_metadata_from_items(&expected)),
    );
}
