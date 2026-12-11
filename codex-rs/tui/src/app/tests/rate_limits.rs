use super::*;
use crate::app_event::RateLimitReadError;
use codex_app_server_protocol::AccountRateLimitsUpdatedNotification;
use codex_app_server_protocol::CodexErrorInfo;
use codex_app_server_protocol::CreditsSnapshot;
use codex_app_server_protocol::ErrorNotification;
use codex_app_server_protocol::GetAccountRateLimitsResponse;
use codex_app_server_protocol::RateLimitReachedType;
use codex_app_server_protocol::RateLimitResetCreditsSummary;
use codex_app_server_protocol::RateLimitSnapshot;
use codex_app_server_protocol::RateLimitWindow;
use codex_app_server_protocol::ThreadStartParams;
use codex_app_server_protocol::ThreadStartResponse;
use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use pretty_assertions::assert_eq;

pub(super) fn rate_limit_snapshot(
    used_percent: i32,
    rate_limit_reached_type: Option<RateLimitReachedType>,
    spend_control_reached: Option<bool>,
) -> RateLimitSnapshot {
    RateLimitSnapshot {
        limit_id: Some("codex".to_string()),
        limit_name: None,
        normal_model_slug: None,
        primary: Some(RateLimitWindow {
            used_percent,
            window_duration_mins: Some(300),
            resets_at: None,
        }),
        secondary: None,
        credits: Some(CreditsSnapshot {
            has_credits: true,
            unlimited: false,
            balance: None,
        }),
        individual_limit: None,
        spend_control_reached,
        plan_type: None,
        rate_limit_reached_type,
    }
}

pub(super) fn account_rate_limits_response(
    snapshot: RateLimitSnapshot,
) -> GetAccountRateLimitsResponse {
    GetAccountRateLimitsResponse {
        ordinary_usage_allowed: None,
        account_id: None,
        rate_limit_upsell: None,
        rate_limits: snapshot,
        rate_limits_by_limit_id: None,
        rate_limit_reset_credits: Some(RateLimitResetCreditsSummary {
            available_count: 0,
            credits: None,
        }),
    }
}

async fn deliver_rolling_rate_limit_snapshot(
    app: &mut App,
    app_server: &AppServerSession,
    snapshot: RateLimitSnapshot,
) {
    app.handle_app_server_event(
        app_server,
        codex_app_server_client::AppServerEvent::ServerNotification(Box::new(
            ServerNotification::AccountRateLimitsUpdated(AccountRateLimitsUpdatedNotification {
                rate_limits: snapshot,
            }),
        )),
    )
    .await;
}

fn render_status_output(
    app: &mut App,
    app_event_rx: &mut tokio::sync::mpsc::UnboundedReceiver<AppEvent>,
) -> String {
    while app_event_rx.try_recv().is_ok() {}
    app.chat_widget.show_status(/*quota_request*/ None);
    let popup = render_bottom_popup(&app.chat_widget, /*width*/ 120);
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Esc));
    popup
}

fn deliver_usage_limit_error(app: &mut App) {
    app.chat_widget.handle_server_notification(
        ServerNotification::Error(ErrorNotification {
            error: AppServerTurnError {
                misalignment: None,
                message: "Usage limit reached.".to_string(),
                codex_error_info: Some(CodexErrorInfo::UsageLimitExceeded),
                additional_details: None,
            },
            will_retry: false,
            thread_id: "thread-1".to_string(),
            turn_id: "turn-1".to_string(),
        }),
        /*replay_kind*/ None,
    );
}

async fn legacy_rate_limits_server(
    config: &Config,
    capabilities: session_lifecycle_requests::HistoryCapabilities,
) -> Result<session_lifecycle_requests::RecordingAppServer> {
    session_lifecycle_requests::start_recording_app_server_with_history(
        config,
        capabilities,
        /*blocked_thread_list*/ None,
        /*failed_thread_name*/ None,
        crate::ThreadParamsMode::Remote,
        LoaderOverrides::without_managed_config_for_tests(),
    )
    .await
}

#[tokio::test]
async fn remote_account_retries_without_params_on_legacy_server() -> Result<()> {
    use session_lifecycle_requests::HistoryCapabilities;

    let (mut app, mut events, _ops) = make_test_app_with_channels().await;
    set_chatgpt_auth(&mut app.chat_widget);
    let mut tui = crate::tui::test_support::make_test_tui()?;
    for (capabilities, balance) in [
        (
            HistoryCapabilities::LegacyRateLimits,
            "32 of 100 credits used",
        ),
        (
            HistoryCapabilities::LegacyRateLimitsIgnoresThreadId,
            "$32.00 of $100.00 used",
        ),
    ] {
        let (mut server, requests, proxy) =
            Box::pin(legacy_rate_limits_server(&app.config, capabilities)).await?;
        app.refresh_rate_limits(&server, RateLimitRefreshOrigin::Periodic);
        let loaded = backend_banner_recovery_tests::next_rate_limits_loaded(&mut events).await?;
        assert_matches!(&loaded, AppEvent::RateLimitsLoaded { result: Ok(_), .. });
        Box::pin(app.handle_event(&mut tui, &mut server, loaded)).await?;
        let card = render_status_output(&mut app, &mut events);
        assert!(card.contains(balance), "{card}");
        let params =
            session_lifecycle_requests::recorded_params(&requests, "account/rateLimits/read");
        assert!(params[0].is_object());
        assert_eq!(params[0]["threadId"], serde_json::Value::Null);
        if capabilities == HistoryCapabilities::LegacyRateLimits {
            assert_eq!(&params[1..], &[serde_json::Value::Null]);
        } else {
            assert_eq!(params.len(), 1);
        }
        server.shutdown().await?;
        proxy.await??;
    }
    Ok(())
}

#[tokio::test]
async fn monthly_provider_notice_waits_for_fresh_spend_after_a_thread_switch() -> Result<()> {
    use codex_app_server_protocol::SpendControlLimitSnapshot;
    use codex_app_server_protocol::SpendControlUnit;

    let (mut app, mut events, _) = make_test_app_with_channels().await;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    app.config.model_provider_id = "gateway".into();
    app.config.model_providers.insert(
        "gateway".into(),
        codex_model_provider_info::ModelProviderInfo {
            name: "Gateway".into(),
            usage_url: Some("https://gateway.example.com/v1/usage/me".into()),
            ..Default::default()
        },
    );
    let mut usage = rate_limit_snapshot(
        /*used_percent*/ 10,
        /*rate_limit_reached_type*/ None,
        /*spend_control_reached*/ Some(false),
    );
    usage.primary = None;
    usage.credits = None;
    usage.limit_id = Some("gateway".into());
    usage.individual_limit = Some(SpendControlLimitSnapshot {
        unit: SpendControlUnit::Usd,
        limit: "10.00".into(),
        used: "8.90".into(),
        remaining_percent: 11,
        resets_at: (chrono::Local::now() + chrono::Duration::days(/*days*/ 1)).timestamp(),
    });
    let mut warnings = || {
        std::iter::from_fn(|| events.try_recv().ok())
            .filter(|event| {
                matches!(event, AppEvent::InsertHistoryCell(cell)
                    if lines_to_single_string(&cell.display_lines(/*width*/ 120))
                        .contains("Monthly spend is at"))
            })
            .count()
    };
    let first = ThreadId::new();
    let second = ThreadId::new();
    for (id, expected_warnings) in [(first, 1), (second, 0)] {
        let mut session = test_thread_session(id, app.config.cwd.to_path_buf());
        session.model_provider_id = "gateway".into();
        let init = app.chatwidget_init_for_forked_or_resumed_thread(
            &mut tui,
            app.config.clone(),
            /*initial_user_message*/ None,
        );
        app.install_thread_widget(id, init, Some(&session), app.task_root, id == second);
        app.chat_widget.handle_thread_session_quiet(session);
        assert!(app.chat_widget.usage_notice(/*width*/ 88).is_none());
        if id == second {
            let limit = usage.individual_limit.as_mut().unwrap();
            limit.used = "9.10".into();
            limit.remaining_percent = 9;
        }
        app.chat_widget.on_provider_usage_read(&usage);
        assert_eq!(warnings(), expected_warnings);
        assert!(app.chat_widget.usage_notice(/*width*/ 88).is_some());
    }
    // Returning to a retained view restores its own balance, even for the same provider ID.
    app.select_loaded_view(app.thread_view_key(first));
    let notice = app.chat_widget.usage_notice(/*width*/ 88).unwrap();
    assert!(notice.to_string().contains("11% left"));

    let mut session = test_thread_session(ThreadId::new(), app.config.cwd.to_path_buf());
    session.model_provider_id = "gateway".into();
    app.chat_widget.handle_thread_session_quiet(session);
    assert!(app.chat_widget.usage_notice(/*width*/ 88).is_none());
    app.chat_widget.on_provider_usage_read(&usage);
    assert_eq!(warnings(), 0);

    app.chat_widget.update_account_state(
        /*status_account_display*/ None, /*plan_type*/ None,
        /*has_chatgpt_account*/ false, /*has_codex_backend_auth*/ false,
    );
    assert!(app.chat_widget.usage_notice(/*width*/ 88).is_none());
    app.chat_widget.on_provider_usage_read(&usage);
    assert_eq!(warnings(), 1);

    usage.individual_limit.as_mut().unwrap().resets_at = chrono::Local::now().timestamp() - 1;
    app.chat_widget.on_provider_usage_read(&usage);
    assert!(app.chat_widget.usage_notice(/*width*/ 88).is_none());
    assert_eq!(warnings(), 0);
    Ok(())
}

#[tokio::test]
async fn provider_usage_refreshes_status_and_rejects_stale_thread_reads() -> Result<()> {
    use super::backend_banner_recovery_tests::next_rate_limits_loaded;
    use session_lifecycle_requests::HistoryCapabilities;
    use wiremock::Mock;
    use wiremock::MockServer;
    use wiremock::ResponseTemplate;
    use wiremock::matchers::method;
    use wiremock::matchers::path;

    let gateway = MockServer::start().await;
    let home = tempdir()?;
    let url = gateway.uri();
    // A gateway can have the same ID as the primary ChatGPT limit.
    std::fs::write(
        home.path().join("config.toml"),
        format!(
            r#"
model_provider = "codex"
[model_providers.codex]
name = "Gateway"
base_url = "{url}/v1"
usage_url = "{url}/unavailable"
experimental_bearer_token = "fake-provider-token"

[model_providers.configured]
name = "Configured gateway"
base_url = "{url}/v1"
experimental_bearer_token = "fake-provider-token"
"#
        ),
    )?;
    Mock::given(method("GET"))
        .and(path("/v1/usage/me"))
        .respond_with(
            ResponseTemplate::new(/*s*/ 200).set_body_json(serde_json::json!({
                "reached": false,
                "usage_periods": [{
                    "period": "month", "period_start": 1793491200, "period_end": 1796083200,
                    "current_usage_amount": {"amount": "12.34", "unit": "usd"},
                    "effective_usage_limit": {"amount": "20.00", "unit": "usd"}
                }]
            })),
        )
        .expect(/*r*/ 4)
        .mount(&gateway)
        .await;
    let (mut app, mut events, _) = make_test_app_with_channels().await;
    app.config = ConfigBuilder::default()
        .codex_home(home.path().into())
        .build()
        .await?;
    app.app_server_target = AppServerTarget::Remote {
        endpoint: crate::resolve_remote_addr("ws://127.0.0.1:4500")?,
    };
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let init = app.chatwidget_init_for_forked_or_resumed_thread(
        &mut tui,
        app.config.clone(),
        /*initial_user_message*/ None,
    );
    app.replace_chat_widget(ChatWidget::new_with_app_event(init));
    app.chat_widget.forget_inherited_quota_provider();
    let (mut server, requests, proxy) =
        Box::pin(session_lifecycle_requests::start_recording_remote_app_server(&app.config))
            .await?;
    app.chat_widget.thread_params_mode = server.thread_params_mode();

    // Only the server sees the first thread's effective URL. Both widgets see the same definition.
    let provider = app.chat_widget.config_ref().model_providers["codex"].clone();
    let handle = server.request_handle();
    let set_usage_url = |path: &str| {
        let edit = crate::config_update::replace_config_value(
            "model_providers.codex.usage_url",
            format!("{url}{path}").into(),
        );
        crate::config_update::write_config_batch(handle.clone(), vec![edit])
    };
    set_usage_url("/v1/usage/me").await?;
    // The first poll is due immediately on live attachment, never on the default gateway.
    assert_eq!(app.rate_limit_poll_deadline(), None);
    app.refresh_rate_limits(&server, RateLimitRefreshOrigin::Periodic);
    let started = Box::pin(server.start_thread(&app.config)).await?;
    let first = started.session.thread_id;
    app.enqueue_primary_thread_session(started.session, started.turns)
        .await?;
    app.drain_active_thread_events(&mut tui).await?;
    assert!(app.rate_limit_poll_deadline().unwrap() <= std::time::Instant::now());
    app.ensure_thread_channel(first).mark_replay_only();
    assert_eq!(app.rate_limit_poll_deadline(), None);
    app.refresh_rate_limits(&server, RateLimitRefreshOrigin::Periodic);
    app.ensure_thread_channel(first).mark_live();
    let mut rolling = rate_limit_snapshot(
        /*used_percent*/ 25, /*rate_limit_reached_type*/ None,
        /*spend_control_reached*/ None,
    );
    rolling.credits = None;
    deliver_rolling_rate_limit_snapshot(&mut app, &server, rolling.clone()).await;
    let request_id = uuid::Uuid::new_v4();
    app.chat_widget.show_status(Some(request_id));
    app.refresh_rate_limits(
        &server,
        RateLimitRefreshOrigin::StatusCommand { request_id },
    );
    let loaded = next_rate_limits_loaded(&mut events).await?;
    assert_matches!(&loaded, AppEvent::RateLimitsLoaded { result: Ok(_), .. });
    Box::pin(app.handle_event(&mut tui, &mut server, loaded)).await?;
    let card = render_bottom_popup(&app.chat_widget, /*width*/ 120);
    assert!(card.contains("$12.34 of $20.00 used"), "{card}");
    assert!(card.contains("75% left"), "{card}");
    assert!(!card.contains("chatgpt.com/settings/usage"));
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Esc));

    // A later rolling window must retain the monthly spend and gateway name.
    rolling.primary.as_mut().unwrap().used_percent = 35;
    deliver_rolling_rate_limit_snapshot(&mut app, &server, rolling).await;
    let card = render_status_output(&mut app, &mut events);
    assert!(card.contains("$12.34 of $20.00 used"), "{card}");
    assert!(
        card.contains("Gateway 5h limit") && card.contains("65% left"),
        "{card}"
    );

    // Selecting an already loaded chat must leave the original gateway balance in its own view.
    let first_key = app.thread_view_key(first);
    let peer = app.thread_view_key(ThreadId::new());
    let mut session = test_thread_session(peer.thread_id, app.config.cwd.to_path_buf());
    session.model_provider_id = "codex".into();
    let mut widget = super::view_routing_tests::widget(&app, &mut tui);
    widget.handle_thread_session_quiet(session);
    app.insert_attached_widget(peer, widget, app.task_root);
    app.select_loaded_view(peer);
    assert!(!render_status_output(&mut app, &mut events).contains("Monthly spend"));
    app.select_loaded_view(first_key);
    assert!(render_status_output(&mut app, &mut events).contains("$12.34 of $20.00 used"));

    // The second chat resolves the same ID to another endpoint on the remote server.
    app.refresh_rate_limits(&server, RateLimitRefreshOrigin::Periodic);
    let late = next_rate_limits_loaded(&mut events).await?;
    assert_matches!(&late, AppEvent::RateLimitsLoaded { result: Ok(_), .. });
    set_usage_url("/unavailable").await?;
    Mock::given(method("GET"))
        .and(path("/unavailable"))
        .respond_with(ResponseTemplate::new(/*s*/ 404))
        .expect(/*r*/ 1)
        .mount(&gateway)
        .await;
    let second = crate::tests::write_session_rollout(
        home.path(),
        "2026-01-02T00-00-00",
        "2026-01-02T00:00:00Z",
        "Second chat",
        "codex",
        app.config.cwd.as_path(),
    )?;
    let resume = AppEvent::ResumeSessionByIdOrName(second.to_string());
    Box::pin(app.handle_event(&mut tui, &mut server, resume)).await?;
    app.drain_active_thread_events(&mut tui).await?;
    assert_eq!(app.active_thread_id(), Some(second));
    assert_eq!(
        app.chat_widget.config_ref().model_providers["codex"],
        provider
    );
    assert!(!render_status_output(&mut app, &mut events).contains("Monthly spend"));
    Box::pin(app.handle_event(&mut tui, &mut server, late)).await?;
    assert!(app.rate_limit_poll_deadline().unwrap() <= std::time::Instant::now());
    let request_id = uuid::Uuid::new_v4();
    app.chat_widget.show_status(Some(request_id));
    app.refresh_rate_limits(
        &server,
        RateLimitRefreshOrigin::StatusCommand { request_id },
    );
    let loaded = next_rate_limits_loaded(&mut events).await?;
    assert_matches!(&loaded, AppEvent::RateLimitsLoaded { result: Err(_), .. });
    Box::pin(app.handle_event(&mut tui, &mut server, loaded)).await?;
    let card = render_bottom_popup(&app.chat_widget, /*width*/ 120);
    assert!(card.contains("data not available yet"), "{card}");
    assert!(!card.contains("Monthly spend"), "{card}");
    assert!(
        app.rate_limit_poll_deadline().is_some(),
        "HTTP failures are retryable"
    );
    let params = session_lifecycle_requests::recorded_params(&requests, "account/rateLimits/read");
    assert_eq!(
        params
            .iter()
            .map(|p| p["threadId"].clone())
            .collect::<Vec<_>>(),
        [first, first, second].map(|id| serde_json::json!(id))
    );
    // Neither rejecting nor silently ignoring threadId may substitute the account's balance.
    for capabilities in [
        HistoryCapabilities::LegacyRateLimits,
        HistoryCapabilities::LegacyRateLimitsIgnoresThreadId,
    ] {
        let (mut server, requests, proxy) =
            Box::pin(legacy_rate_limits_server(&app.config, capabilities)).await?;
        app.refresh_rate_limits(&server, RateLimitRefreshOrigin::Periodic);
        let loaded = next_rate_limits_loaded(&mut events).await?;
        assert_matches!(&loaded, AppEvent::RateLimitsLoaded { result: Err(_), .. });
        Box::pin(app.handle_event(&mut tui, &mut server, loaded)).await?;
        assert!(!render_status_output(&mut app, &mut events).contains("Monthly spend"));
        assert_eq!(
            session_lifecycle_requests::recorded_params(&requests, "account/rateLimits/read"),
            vec![serde_json::json!({
                "threadId": second,
                "supportsLunaReserve": true,
                "excludeResetCreditDetails": true,
            })]
        );
        server.shutdown().await?;
        proxy.await??;
    }

    // A live thread can add a whole provider or just the endpoint missing from config/read.
    // A definitive negative answer must stay with its own thread.
    let endpoint = format!("{url}/v1/usage/me");
    for (provider_id, usage_url) in [
        ("thread-only", None),
        ("thread-only", Some(&endpoint)),
        ("configured", None),
        ("configured", Some(&endpoint)),
    ] {
        let mut provider = serde_json::json!({
            "name": "Thread gateway",
            "base_url": format!("{url}/v1"),
            "experimental_bearer_token": "fake-provider-token"
        });
        if let Some(url) = usage_url {
            provider["usage_url"] = serde_json::json!(url);
        }
        let started: ThreadStartResponse = handle
            .request_typed(ClientRequest::ThreadStart {
                request_id: server.next_request_id(),
                params: ThreadStartParams {
                    model_provider: Some(provider_id.into()),
                    config: Some(HashMap::from([(
                        format!("model_providers.{provider_id}"),
                        provider,
                    )])),
                    ..Default::default()
                },
            })
            .await?;
        // Materialize the thread so /resume can read its history.
        let id = ThreadId::from_string(&started.thread.id)?;
        server.thread_inject_items(id, vec![serde_json::from_str(
            r#"{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Saved chat"}]}"#,
        )?]).await?;
        let resume = AppEvent::ResumeSessionByIdOrName(id.to_string());
        Box::pin(app.handle_event(&mut tui, &mut server, resume)).await?;
        app.drain_active_thread_events(&mut tui).await?;
        assert_eq!(
            app.active_thread_id(),
            Some(id),
            "{}",
            next_history_message(&mut events)
        );
        assert_eq!(app.chat_widget.quota_provider_id(), provider_id);
        let config = app.chat_widget.config_ref();
        let default = config.model_providers.get(provider_id);
        assert_eq!(default.is_some(), provider_id == "configured");
        assert!(default.is_none_or(|provider| provider.usage_url.is_none()));
        assert!(
            app.rate_limit_poll_deadline()
                .is_some_and(|deadline| deadline <= std::time::Instant::now()),
            "expected an immediate usage read for {provider_id}"
        );
        let request_id = uuid::Uuid::new_v4();
        app.chat_widget.show_status(Some(request_id));
        app.refresh_rate_limits(
            &server,
            RateLimitRefreshOrigin::StatusCommand { request_id },
        );
        let loaded = next_rate_limits_loaded(&mut events).await?;
        Box::pin(app.handle_event(&mut tui, &mut server, loaded)).await?;
        let card = render_bottom_popup(&app.chat_widget, /*width*/ 120);
        let reads =
            session_lifecycle_requests::recorded_params(&requests, "account/rateLimits/read");
        assert_eq!(reads.last().unwrap()["threadId"], id.to_string());
        assert_eq!(
            card.contains("$12.34 of $20.00 used"),
            usage_url.is_some(),
            "{card}"
        );
        assert_eq!(
            app.rate_limit_poll_deadline().is_some(),
            usage_url.is_some()
        );
        assert_eq!(
            app.chat_widget.rate_limit_source().is_some(),
            usage_url.is_some()
        );
    }
    gateway.verify().await;
    server.shutdown().await?;
    proxy.await??;
    Ok(())
}

#[tokio::test]
async fn backend_banner_state_survives_widget_replacement() -> Result<()> {
    for dismiss in [false, true] {
        let (mut app, _rx, _op_rx) = make_test_app_with_channels().await;
        set_chatgpt_auth(&mut app.chat_widget);
        let mut response = account_rate_limits_response(rate_limit_snapshot(
            /*used_percent*/ 100, /*rate_limit_reached_type*/ None,
            /*spend_control_reached*/ None,
        ));
        response.rate_limit_upsell = Some(serde_json::json!({
            "banner_type": "plus_rate_limit_reached", "title": "Usage limit reached",
            "presentation": "dismissible",
            "description": "Choose how to continue.",
            "ctas": [{"action": "view_usage", "label": "View usage"}]
        }));
        app.chat_widget.update_backend_banner(&response);
        assert!(render_bottom_popup(&app.chat_widget, /*width*/ 90).contains("View usage"));
        if dismiss {
            app.chat_widget
                .handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        }
        let mut tui = crate::tui::test_support::make_test_tui()?;
        let init = app.chatwidget_init_for_forked_or_resumed_thread(
            &mut tui,
            app.config.clone(),
            /*initial_user_message*/ None,
        );
        app.replace_chat_widget(ChatWidget::new_with_app_event(init));
        set_active_cell(
            &mut app.chat_widget,
            Box::new(PlainHistoryCell::new(Vec::new())),
        );
        app.chat_widget.pre_draw_tick();
        assert_eq!(
            render_bottom_popup(&app.chat_widget, /*width*/ 90).contains("View usage"),
            !dismiss
        );
        app.chat_widget.update_backend_banner(&response);
        assert_eq!(
            render_bottom_popup(&app.chat_widget, /*width*/ 90).contains("View usage"),
            !dismiss
        );
        response.rate_limit_upsell = None;
        app.chat_widget.update_backend_banner(&response);
        assert!(!render_bottom_popup(&app.chat_widget, /*width*/ 90).contains("View usage"));
    }
    Ok(())
}

#[tokio::test]
async fn accepted_rate_limit_read_updates_billing_after_its_status_card_is_gone() -> Result<()> {
    use codex_protocol::account::PlanType;

    let (mut app, mut events, _) = make_test_app_with_channels().await;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let mut server =
        crate::start_embedded_app_server_for_picker(app.chat_widget.config_ref()).await?;
    let card_id = uuid::Uuid::new_v4();
    app.chat_widget.show_status(Some(card_id));
    let origin = RateLimitRefreshOrigin::StatusCommand {
        request_id: card_id,
    };
    let (request_id, hard_stop_generation) = app
        .rate_limit_refresh_state
        .start(origin, &mut app.rate_limit_hard_stop_generation)
        .unwrap();
    let mut replacement = app.chatwidget_init_for_forked_or_resumed_thread(
        &mut tui,
        app.config.clone(),
        /*initial_user_message*/ None,
    );
    replacement.has_codex_backend_auth = true;
    replacement.has_chatgpt_account = true;
    replacement.initial_plan_type = Some(PlanType::Plus);
    replacement.local_settings.tui.status_line = Some(vec!["estimated-thread-cost".into()]);
    app.replace_chat_widget(ChatWidget::new_with_app_event(replacement));
    let thread = ThreadId::new();
    let mut session = test_thread_session(thread, app.config.cwd.to_path_buf());
    session.model_provider_id = "openai".into();
    app.enqueue_primary_thread_session(session, Vec::new())
        .await?;
    app.drain_active_thread_events(&mut tui).await?;
    while events.try_recv().is_ok() {}

    let quota = serde_json::from_value(serde_json::json!({"planType": "business"}))?;
    Box::pin(app.handle_event(
        &mut tui,
        &mut server,
        AppEvent::RateLimitsLoaded {
            request_id,
            origin,
            hard_stop_generation,
            source: RateLimitSource::Account,
            result: Ok(account_rate_limits_response(quota)),
        },
    ))
    .await?;
    assert_eq!(
        app.chat_widget.current_plan_type(),
        Some(PlanType::Business)
    );
    assert!(std::iter::from_fn(|| events.try_recv().ok()).any(|event|
        matches!(event, AppEvent::RefreshThreadUsage { thread_id, .. } if thread_id == thread)));
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn rolling_workspace_hard_stops_invalidate_older_rate_limit_reads() -> Result<()> {
    let (mut app, _app_event_rx, _op_rx) = make_test_app_with_channels().await;
    let app_server = crate::start_embedded_app_server_for_picker(app.chat_widget.config_ref())
        .await
        .expect("embedded app server");

    let cases = [
        (None, None, false),
        (Some(RateLimitReachedType::RateLimitReached), None, false),
        (None, Some(false), false),
        (None, Some(true), true),
        (
            Some(RateLimitReachedType::WorkspaceOwnerCreditsDepleted),
            None,
            true,
        ),
        (
            Some(RateLimitReachedType::WorkspaceMemberCreditsDepleted),
            None,
            true,
        ),
        (
            Some(RateLimitReachedType::WorkspaceOwnerUsageLimitReached),
            None,
            true,
        ),
        (
            Some(RateLimitReachedType::WorkspaceMemberUsageLimitReached),
            None,
            true,
        ),
    ];
    let mut expected_generation = 0;
    for (reached_type, spend_control_reached, invalidates) in cases {
        deliver_rolling_rate_limit_snapshot(
            &mut app,
            &app_server,
            rate_limit_snapshot(
                /*used_percent*/ 95,
                reached_type,
                spend_control_reached,
            ),
        )
        .await;
        if invalidates {
            expected_generation += 1;
        }
        assert_eq!(
            app.rate_limit_hard_stop_generation, expected_generation,
            "reached_type={reached_type:?}, spend_control_reached={spend_control_reached:?}"
        );
    }

    app_server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn stale_rate_limit_reads_preserve_newer_workspace_hard_stop_for_every_origin() -> Result<()>
{
    for origin_name in [
        "startup",
        "status",
        "usage",
        "reset-picker",
        "reset-consume",
    ] {
        let (mut app, mut app_event_rx, _op_rx) = make_test_app_with_channels().await;
        set_chatgpt_auth(&mut app.chat_widget);
        let mut tui = crate::tui::test_support::make_test_tui()?;
        let mut app_server = Box::pin(crate::start_embedded_app_server_for_picker(
            app.chat_widget.config_ref(),
        ))
        .await?;

        app.chat_widget
            .on_rate_limit_snapshot(Some(rate_limit_snapshot(
                /*used_percent*/ 20,
                /*rate_limit_reached_type*/ None,
                Some(false),
            )));
        let origin = match origin_name {
            "startup" => RateLimitRefreshOrigin::StartupPrefetch {
                reset_hint_request_id: app.chat_widget.start_rate_limit_reset_startup_check(),
            },
            "status" => {
                let request_id = uuid::Uuid::new_v4();
                app.chat_widget.show_status(Some(request_id));
                app.chat_widget
                    .handle_key_event(KeyEvent::from(KeyCode::Esc));
                RateLimitRefreshOrigin::StatusCommand { request_id }
            }
            "usage" => {
                let startup_request_id = app.chat_widget.start_rate_limit_reset_startup_check();
                app.chat_widget.finish_rate_limit_reset_hint_refresh(
                    startup_request_id,
                    Vec::new(),
                    Ok(RateLimitResetCreditsSummary {
                        available_count: 0,
                        credits: None,
                    }),
                );
                app.chat_widget.insert_str("/usage");
                app.chat_widget
                    .handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
                app.chat_widget
                    .handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
                loop {
                    match app_event_rx.try_recv() {
                        Ok(AppEvent::RefreshRateLimits { origin }) => break origin,
                        Ok(_) => {}
                        other => panic!("expected usage refresh request, got {other:?}"),
                    }
                }
            }
            "reset-picker" => RateLimitRefreshOrigin::ResetPicker {
                request_id: app.chat_widget.show_rate_limit_reset_loading_popup(),
            },
            "reset-consume" => RateLimitRefreshOrigin::ResetConsume {
                request_id: app.chat_widget.show_rate_limit_reset_consuming_popup(),
            },
            _ => unreachable!("unknown refresh origin"),
        };
        let read_generation = app.rate_limit_hard_stop_generation;
        let mut rolling_snapshot = rate_limit_snapshot(
            /*used_percent*/ 95,
            Some(RateLimitReachedType::WorkspaceMemberUsageLimitReached),
            Some(true),
        );
        if origin_name == "reset-picker" {
            rolling_snapshot.limit_id = Some("codex_other".to_string());
        }
        deliver_rolling_rate_limit_snapshot(&mut app, &app_server, rolling_snapshot).await;
        assert_ne!(read_generation, app.rate_limit_hard_stop_generation);

        let control = Box::pin(app.handle_event(
            &mut tui,
            &mut app_server,
            AppEvent::RateLimitsLoaded {
                request_id: 0,
                origin,
                hard_stop_generation: read_generation,
                source: RateLimitSource::Account,
                result: Ok(account_rate_limits_response(rate_limit_snapshot(
                    /*used_percent*/ 0,
                    /*rate_limit_reached_type*/ None,
                    Some(false),
                ))),
            },
        ))
        .await?;
        assert!(matches!(control, AppRunControl::Continue));

        let popup = render_bottom_popup(&app.chat_widget, /*width*/ 100);
        match origin_name {
            "usage" => assert!(
                popup.contains("Redeem reset    None available"),
                "expected usage reset availability, got: {popup}"
            ),
            "reset-picker" => {
                assert!(popup.contains("You don't have any usage limit resets available."));
            }
            "reset-consume" => {
                assert!(popup.contains("Usage reset. You have 0 usage limit resets left."));
            }
            "startup" | "status" => {}
            _ => unreachable!("unknown refresh origin"),
        }

        let status = render_status_output(&mut app, &mut app_event_rx);
        assert!(
            status.contains("80% left"),
            "expected {origin_name} to preserve the last account usage snapshot, got: {status}"
        );
        deliver_usage_limit_error(&mut app);
        let popup = render_bottom_popup(&app.chat_widget, /*width*/ 100);
        assert!(
            popup.contains("Request a limit increase from your owner"),
            "expected {origin_name} to preserve workspace error routing, got: {popup}"
        );

        app_server.shutdown().await?;
    }

    Ok(())
}

#[tokio::test]
async fn stale_rate_limit_read_does_not_dismiss_visible_workspace_advisory() -> Result<()> {
    let (mut app, _app_event_rx, _op_rx) = make_test_app_with_channels().await;
    set_chatgpt_auth(&mut app.chat_widget);
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let mut app_server = Box::pin(crate::start_embedded_app_server_for_picker(
        app.chat_widget.config_ref(),
    ))
    .await?;
    let request_id = uuid::Uuid::new_v4();
    app.chat_widget.show_status(Some(request_id));
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Esc));
    let read_generation = app.rate_limit_hard_stop_generation;

    deliver_rolling_rate_limit_snapshot(
        &mut app,
        &app_server,
        rate_limit_snapshot(
            /*used_percent*/ 95,
            Some(RateLimitReachedType::WorkspaceMemberUsageLimitReached),
            Some(true),
        ),
    )
    .await;
    app.chat_widget.handle_server_notification(
        turn_completed_notification(ThreadId::new(), "turn-1", TurnStatus::Completed),
        /*replay_kind*/ None,
    );
    assert!(
        render_bottom_popup(&app.chat_widget, /*width*/ 100).contains("Approaching rate limits")
    );

    Box::pin(app.handle_event(
        &mut tui,
        &mut app_server,
        AppEvent::RateLimitsLoaded {
            request_id: 0,
            origin: RateLimitRefreshOrigin::StatusCommand { request_id },
            hard_stop_generation: read_generation,
            source: RateLimitSource::Account,
            result: Ok(account_rate_limits_response(rate_limit_snapshot(
                /*used_percent*/ 0,
                /*rate_limit_reached_type*/ None,
                Some(false),
            ))),
        },
    ))
    .await?;

    assert!(
        render_bottom_popup(&app.chat_widget, /*width*/ 100).contains("Approaching rate limits")
    );
    app_server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn post_hard_stop_rate_limit_read_clears_recovered_workspace_limit() -> Result<()> {
    let (mut app, mut app_event_rx, _op_rx) = make_test_app_with_channels().await;
    set_chatgpt_auth(&mut app.chat_widget);
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let mut app_server = Box::pin(crate::start_embedded_app_server_for_picker(
        app.chat_widget.config_ref(),
    ))
    .await?;
    deliver_rolling_rate_limit_snapshot(
        &mut app,
        &app_server,
        rate_limit_snapshot(
            /*used_percent*/ 95,
            Some(RateLimitReachedType::WorkspaceMemberUsageLimitReached),
            Some(true),
        ),
    )
    .await;
    let read_generation = app.rate_limit_hard_stop_generation;
    let request_id = uuid::Uuid::new_v4();
    app.chat_widget.show_status(Some(request_id));
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Esc));

    let control = Box::pin(app.handle_event(
        &mut tui,
        &mut app_server,
        AppEvent::RateLimitsLoaded {
            request_id: 0,
            origin: RateLimitRefreshOrigin::StatusCommand { request_id },
            hard_stop_generation: read_generation,
            source: RateLimitSource::Account,
            result: Ok(account_rate_limits_response(rate_limit_snapshot(
                /*used_percent*/ 0,
                /*rate_limit_reached_type*/ None,
                Some(false),
            ))),
        },
    ))
    .await?;
    assert!(matches!(control, AppRunControl::Continue));

    let status = render_status_output(&mut app, &mut app_event_rx);
    assert!(
        status.contains("100% left"),
        "expected recovered limits, got: {status}"
    );
    deliver_usage_limit_error(&mut app);
    let popup = render_bottom_popup(&app.chat_widget, /*width*/ 100);
    assert!(
        !popup.contains("Request a limit increase from your owner"),
        "expected recovered state to clear workspace error routing, got: {popup}"
    );

    app_server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn failed_rate_limit_read_preserves_visible_backend_banner() -> Result<()> {
    let (mut app, _events, _ops) = make_test_app_with_channels().await;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let mut app_server = Box::pin(crate::start_embedded_app_server_for_picker(
        app.chat_widget.config_ref(),
    ))
    .await?;
    let mut response = account_rate_limits_response(rate_limit_snapshot(
        /*used_percent*/ 25,
        /*rate_limit_reached_type*/ None,
        Some(false),
    ));
    response.account_id = Some("workspace-a".into());
    response.rate_limit_upsell = Some(serde_json::json!({
        "banner_type": "workspace_recovery", "presentation": "inline",
        "title": "Workspace needs credits", "description": "Ask your owner for credits.",
        "ctas": []
    }));
    app.chat_widget.update_backend_banner(&response);
    let before = render_bottom_popup(&app.chat_widget, /*width*/ 90);
    assert!(before.contains("Workspace needs credits"));
    let request_id = uuid::Uuid::new_v4();
    app.chat_widget.show_status(Some(request_id));
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Esc));
    let generation = app.rate_limit_hard_stop_generation;
    app.handle_event(
        &mut tui,
        &mut app_server,
        AppEvent::RateLimitsLoaded {
            request_id: 0,
            origin: RateLimitRefreshOrigin::StatusCommand { request_id },
            hard_stop_generation: generation,
            source: RateLimitSource::Account,
            result: Err(RateLimitReadError::Failed("transient test failure".into())),
        },
    )
    .await?;
    assert_eq!(render_bottom_popup(&app.chat_widget, /*width*/ 90), before);
    app_server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn backend_banner_reads_ignore_older_completions() -> Result<()> {
    let (mut app, _events, _ops) = make_test_app_with_channels().await;
    set_chatgpt_auth(&mut app.chat_widget);
    let mut session = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    app.chat_widget.set_model("test-model-a");
    let mut current = account_rate_limits_response(rate_limit_snapshot(
        /*used_percent*/ 100, /*rate_limit_reached_type*/ None,
        /*spend_control_reached*/ None,
    ));
    current.rate_limit_upsell = Some(serde_json::json!({
        "banner_type":"selected_model_limit", "model_slug":"test-model-a", "presentation":"inline",
        "title":"Selected model usage exhausted", "description":"Contact your owner.", "ctas":[]
    }));
    for request_id in 1..=5 {
        app.rate_limit_refresh_state
            .start(
                RateLimitRefreshOrigin::StatusCommand {
                    request_id: uuid::Uuid::from_u128(request_id),
                },
                &mut app.rate_limit_hard_stop_generation,
            )
            .unwrap();
    }
    for (id, generation, result, expect_visible) in [
        (2, 0, Ok(current.clone()), true),
        (
            1,
            0,
            Ok({
                let mut absent = current.clone();
                absent.rate_limit_upsell = None;
                absent
            }),
            true,
        ),
        (
            4,
            0,
            Err(RateLimitReadError::Failed("transient failure".into())),
            true,
        ),
        (
            3,
            0,
            Ok({
                let mut absent = current.clone();
                absent.rate_limit_upsell = None;
                absent
            }),
            false,
        ),
        (5, 0, Ok(current.clone()), true),
    ] {
        app.handle_event(
            &mut tui,
            &mut session,
            AppEvent::RateLimitsLoaded {
                request_id: id,
                origin: RateLimitRefreshOrigin::StatusCommand {
                    request_id: uuid::Uuid::from_u128(id.into()),
                },
                hard_stop_generation: generation,
                source: RateLimitSource::Account,
                result,
            },
        )
        .await?;
        assert_eq!(
            render_bottom_popup(&app.chat_widget, /*width*/ 90)
                .contains("Selected model usage exhausted"),
            expect_visible
        );
    }
    session.shutdown().await?;
    Ok(())
}
