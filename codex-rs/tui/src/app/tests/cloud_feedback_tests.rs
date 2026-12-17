#![cfg(test)]

//! Exercise Cloud feedback from consent through receipt delivery across editor changes.

use super::*;
use crate::app_event::FeedbackConsent;
use crate::app_event::FeedbackDestination;
use crate::chatwidget::tests::helpers::render_bottom_popup;
use codex_app_server_client::CloudClient;
use codex_app_server_client::CloudOperation;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn cloud_feedback_survives_failed_reconnect_only_in_its_original_thread() -> Result<()> {
    let (mut app, _events, _ops) = make_test_app_with_channels().await;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    app.app_server_target = AppServerTarget::Cloud;
    let id = ThreadId::new();
    app.bind_thread_view(Some(id));
    app.configure_test_thread_quiet(id);
    let origin = app.selected_backend_id().thread(id);
    assert!(app.begin_reconnect());
    let error = crate::history_cell::new_error_event("Feedback upload failed".into());
    app.threads
        .pending_feedback
        .insert(origin, vec![Box::new(error)]);
    let before = app.transcript_cells.len();
    app.flush_cloud_feedback(&mut tui, /*has_pending_app_events*/ false);
    app.reconnect_failed();
    app.bind_thread_view(Some(ThreadId::new()));
    app.flush_cloud_feedback(&mut tui, /*has_pending_app_events*/ false);
    assert_eq!(app.transcript_cells.len(), before);

    app.bind_thread_view(Some(id));
    app.thread_views.detach();
    app.flush_cloud_feedback(&mut tui, /*has_pending_app_events*/ false);
    app.flush_cloud_feedback(&mut tui, /*has_pending_app_events*/ false);
    assert_eq!(app.transcript_cells.len(), before + 1);
    let message = &app.transcript_cells[before];
    assert!(
        lines_to_single_string(&message.display_lines(/*width*/ 80))
            .contains("Feedback upload failed")
    );
    Ok(())
}

#[tokio::test]
async fn cloud_feedback_shares_only_the_consented_threads_history() -> Result<()> {
    let (mut app, mut events, _ops) = make_test_app_with_channels().await;
    let (client, mut commands, _notifications) = CloudClient::channel(/*capacity*/ 1);
    let mut server = AppServerSession::new(
        crate::backend_id::BackendId::new(),
        codex_app_server_client::AppServerClient::Cloud(client),
        crate::ThreadParamsMode::Cloud,
    );
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let id = ThreadId::from_string("019b0000-0000-7000-8000-000000000001")?;
    app.bind_test_backend(server.backend_id());
    app.app_server_target = AppServerTarget::Cloud;
    app.bind_thread_view(Some(id));
    app.configure_test_thread_quiet(id);
    while events.try_recv().is_ok() {}

    app.chat_widget
        .restore_user_message_to_composer("/feedback".into());
    for _ in 0..2 {
        app.chat_widget.handle_key_event(KeyCode::Enter.into());
        drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
    }
    insta::assert_snapshot!(
        "consent",
        render_bottom_popup(&app.chat_widget, /*width*/ 80)
    );
    app.chat_widget.handle_key_event(KeyCode::Char('2').into());
    assert!(app.chat_widget.no_modal_or_popup_active());
    assert!(commands.try_recv().is_err());

    // Consent from a different thread cannot authorize this one.
    app.submit_feedback(
        &server,
        FeedbackCategory::Bug,
        /*reason*/ None,
        /*turn_id*/ None,
        FeedbackConsent::CloudHistory(ThreadId::new()),
        FeedbackDestination::OpenAi(None),
    );
    assert!(next_history_message(&mut events).contains("Reopen /feedback"));

    app.chat_widget.open_feedback_consent(
        /*share*/ None,
        FeedbackCategory::Bug,
        crate::ThreadParamsMode::Cloud,
    );
    render_bottom_popup(&app.chat_widget, /*width*/ 80);
    app.chat_widget.handle_key_event(KeyCode::Enter.into());
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
    app.chat_widget.handle_paste("Broken menu".into());
    app.chat_widget.handle_key_event(KeyCode::Enter.into());
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
    let command = commands.recv().await.expect("feedback upload");
    let CloudOperation::Request(request) = command.operation else {
        panic!("expected a request")
    };
    let ClientRequest::FeedbackUpload { params, .. } = *request else {
        panic!("expected an upload without staging files")
    };
    assert_eq!(params.model_request_share, None);
    let consent = ("internal_safety_share_consent".into(), "v1".into());
    assert_eq!(
        params.feedback,
        FeedbackParams {
            classification: "bug".into(),
            reason: Some("Broken menu".into()),
            thread_id: Some(id.to_string()),
            include_logs: true,
            extra_log_files: None,
            tags: Some(BTreeMap::from([consent])),
        }
    );
    let reply = serde_json::json!({ "threadId": "1234567890abcdef1234567890abcdef" });
    command.response.send(Ok(Ok(reply))).unwrap();
    let event = app
        .saved_openings
        .next_event(&mut events)
        .await
        .expect("feedback response");
    // A completion can win the race with already queued navigation.
    app.handle_event(&mut tui, &mut server, event).await?;
    app.flush_cloud_feedback(&mut tui, /*has_pending_app_events*/ true);
    app.bind_test_backend(crate::backend_id::BackendId::new());
    app.flush_cloud_feedback(&mut tui, /*has_pending_app_events*/ false);
    app.bind_test_backend(server.backend_id());
    app.reconnect.offline = true;
    let editor = view_routing_tests::widget(&app, &mut tui);
    app.replace_chat_widget_for_session(editor, /*session*/ None, Some(id));
    app.configure_test_thread_quiet(id);
    app.flush_cloud_feedback(&mut tui, /*has_pending_app_events*/ false);
    app.reconnect.offline = false;
    let before = app.transcript_cells.len();
    app.flush_cloud_feedback(&mut tui, /*has_pending_app_events*/ false);
    app.flush_cloud_feedback(&mut tui, /*has_pending_app_events*/ false);
    assert_eq!(app.transcript_cells.len(), before + 1);
    let receipt = app.transcript_cells.last().expect("committed receipt");
    insta::assert_snapshot!(
        "receipt",
        lines_to_single_string(&receipt.display_lines(/*width*/ 80))
    );
    Ok(())
}
