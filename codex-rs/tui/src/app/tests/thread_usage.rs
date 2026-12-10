use super::*;
use crate::chatwidget::ThreadUsageOutcome;
use codex_app_server_client::AppServerEvent;
use codex_app_server_protocol::AccountUpdatedNotification;
use codex_app_server_protocol::AuthMode;
use codex_app_server_protocol::ThreadUsage;
use codex_protocol::account::PlanType;
use pretty_assertions::assert_eq;
use ratatui::layout::Rect;

async fn app_with_pending_thread_usage()
-> Result<(Box<App>, AppServerSession, tui::Tui, ThreadId, Uuid)> {
    let (mut app, mut app_event_rx, _op_rx) = make_test_app_with_channels().await;
    let thread_id = ThreadId::new();
    app.configure_test_session(test_thread_session(
        thread_id,
        test_path_buf("/tmp/project"),
    ));
    app.chat_widget.update_account_state(
        /*status_account_display*/ None,
        Some(PlanType::Business),
        /*has_chatgpt_account*/ false,
        /*has_codex_backend_auth*/ true,
    );
    while app_event_rx.try_recv().is_ok() {}
    let app_server =
        crate::start_embedded_app_server_for_picker(app.chat_widget.config_ref()).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    tui.terminal.set_viewport_area(Rect::new(
        /*x*/ 0, /*y*/ 21, /*width*/ 80, /*height*/ 3,
    ));

    app.chat_widget.show_status(/*quota_request*/ None);
    let request_id = match app_event_rx.try_recv() {
        Ok(AppEvent::RefreshThreadUsage {
            thread_id: requested_thread_id,
            request_id,
        }) if requested_thread_id == thread_id => request_id,
        other => panic!("expected asynchronous thread usage request, got {other:?}"),
    };
    Ok((app, app_server, tui, thread_id, request_id))
}

fn successful_thread_usage(thread_id: ThreadId, request_id: Uuid) -> AppEvent {
    AppEvent::ThreadUsageLoaded {
        thread_id,
        request_id,
        result: Ok(ThreadUsageOutcome::Available(ThreadUsage {
            native_usage_usd_micros: None,
            thread_id: thread_id.to_string(),
            estimated_usage_credits_micros: 50_000_000,
            estimated_usage_usd_micros: Some(1_820_000),
            groups: Vec::new(),
        })),
    }
}

#[tokio::test]
async fn account_updated_with_backend_only_auth_enables_thread_usage() -> Result<()> {
    let (mut app, mut app_event_rx, _op_rx) = make_test_app_with_channels().await;
    let thread_id = ThreadId::new();
    app.configure_test_session(test_thread_session(
        thread_id,
        test_path_buf("/tmp/project"),
    ));
    while app_event_rx.try_recv().is_ok() {}
    let app_server =
        crate::start_embedded_app_server_for_picker(app.chat_widget.config_ref()).await?;

    app.handle_app_server_event(
        &app_server,
        AppServerEvent::ServerNotification(Box::new(ServerNotification::AccountUpdated(
            AccountUpdatedNotification {
                reason: None,
                auth_mode: Some(AuthMode::AgentIdentity),
                plan_type: Some(PlanType::Business),
            },
        ))),
    )
    .await;

    assert!(!app.chat_widget.has_chatgpt_account());
    assert!(app.chat_widget.has_codex_backend_auth());
    assert_matches!(app_event_rx.try_recv(), Ok(AppEvent::FetchModels { .. }));
    assert_matches!(app_event_rx.try_recv(), Ok(AppEvent::RefreshPluginMentions));
    app.chat_widget.show_status(/*quota_request*/ None);
    assert_matches!(
        app_event_rx.try_recv(),
        Ok(AppEvent::RefreshThreadUsage {
            thread_id: requested_thread_id,
            ..
        }) if requested_thread_id == thread_id
    );
    app_server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn quota_reply_updates_account_in_open_status_view() -> Result<()> {
    let (mut app, mut events, _) = make_test_app_with_channels().await;
    app.chat_widget.update_account_state(
        Some(crate::status::StatusAccountDisplay::ChatGpt {
            email: Some("user@example.com".into()),
            plan: Some("Plus".into()),
            workspace: None,
        }),
        Some(PlanType::Plus),
        /*has_chatgpt_account*/ true,
        /*has_codex_backend_auth*/ true,
    );
    while events.try_recv().is_ok() {}
    let mut tui = crate::tui::test_support::make_test_tui()?;
    tui.terminal.set_viewport_area(Rect::new(
        /*x*/ 0, /*y*/ 21, /*width*/ 80, /*height*/ 3,
    ));
    let mut server =
        crate::start_embedded_app_server_for_picker(app.chat_widget.config_ref()).await?;
    let request_id = uuid::Uuid::new_v4();
    let origin = RateLimitRefreshOrigin::StatusCommand { request_id };
    app.chat_widget.show_status(Some(request_id));
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Left));
    assert!(
        render_bottom_popup(&app.chat_widget, /*width*/ 90).contains("user@example.com (Plus)")
    );

    let (request_id, hard_stop_generation) = app
        .rate_limit_refresh_state
        .start(origin, &mut app.rate_limit_hard_stop_generation)
        .unwrap();
    let quota = serde_json::from_value(serde_json::json!({"planType": "pro"}))?;
    app.handle_event(
        &mut tui,
        &mut server,
        AppEvent::RateLimitsLoaded {
            origin,
            request_id,
            hard_stop_generation,
            source: RateLimitSource::Account,
            result: Ok(super::rate_limits::account_rate_limits_response(quota)),
        },
    )
    .await?;

    assert!(
        render_bottom_popup(&app.chat_widget, /*width*/ 90).contains("user@example.com (Pro 200)")
    );
    assert!(tui.pending_history_lines_for_test().is_empty());
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn thread_usage_reply_updates_only_the_open_status_modal() -> Result<()> {
    for dismiss in [false, true] {
        let (mut app, mut app_server, mut tui, thread_id, request_id) =
            app_with_pending_thread_usage().await?;
        if dismiss {
            app.chat_widget
                .handle_key_event(KeyEvent::from(KeyCode::Esc));
        }
        app.insert_history_cell(
            &mut tui,
            Box::new(PlainHistoryCell::new(vec![Line::from(
                "intervening model output",
            )])),
        );
        let before = tui.pending_history_lines_for_test();
        let history_len = app.transcript_cells.len();
        app.handle_event(
            &mut tui,
            &mut app_server,
            successful_thread_usage(thread_id, request_id),
        )
        .await?;
        let popup = render_bottom_popup(&app.chat_widget, /*width*/ 90);
        assert_eq!(popup.contains("50 credits"), !dismiss, "{popup}");
        assert_eq!(tui.pending_history_lines_for_test(), before);
        assert_eq!(app.transcript_cells.len(), history_len);
        app_server.shutdown().await?;
    }
    Ok(())
}
