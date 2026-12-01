use super::*;
use crate::chatwidget::ThreadUsageOutcome;
use assert_matches::assert_matches;
use codex_app_server_protocol::ThreadUsage;
use codex_app_server_protocol::ThreadUsageBreakdownGroup;
use codex_utils_path_uri::PathUri;

fn report(chat: &ChatWidget) -> Arc<StatusReport> {
    chat.active_status.upgrade().unwrap()
}

#[tokio::test]
async fn status_command_renders_immediately_and_refreshes_rate_limits_for_chatgpt_auth() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    set_chatgpt_auth(&mut chat);

    chat.dispatch_command(SlashCommand::Status);

    let rendered = render_bottom_popup(&chat, /*width*/ 80);
    assert!(rendered.contains("Session status"));
    let request_id = match rx.try_recv() {
        Ok(AppEvent::RefreshRateLimits {
            origin: RateLimitRefreshOrigin::StatusCommand { request_id },
        }) => request_id,
        other => panic!("expected rate-limit refresh request, got {other:?}"),
    };
    chat.finish_status_rate_limit_refresh(request_id, Vec::new());
    assert!(render_bottom_popup(&chat, /*width*/ 80).contains("data not available yet"));
}

#[tokio::test]
async fn status_command_refresh_updates_cached_limits_for_future_status_outputs() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    set_chatgpt_auth(&mut chat);
    chat.status_account_display = Some(crate::status::StatusAccountDisplay::ChatGpt {
        email: Some("user@example.com".into()),
        plan: Some("Plus".into()),
        workspace: None,
    });

    chat.dispatch_command(SlashCommand::Status);

    assert!(report(&chat).copy_text().contains("(Plus)"));
    let first_request_id = match rx.try_recv() {
        Ok(AppEvent::RefreshRateLimits {
            origin: RateLimitRefreshOrigin::StatusCommand { request_id },
        }) => request_id,
        other => panic!("expected rate-limit refresh request, got {other:?}"),
    };

    let mut limits = snapshot(/*percent*/ 92.0);
    limits.plan_type = Some(PlanType::Pro);
    chat.finish_status_rate_limit_refresh(first_request_id, vec![limits]);
    drain_insert_history(&mut rx);

    chat.handle_key_event(KeyCode::Char('c').into());
    assert_matches!(
        rx.try_recv(),
        Ok(AppEvent::CopySelection { text, label, .. })
            if label == "Whole status" && text.contains("8% left") && text.contains("user@example.com (Pro 200)")
    );
    chat.handle_key_event(KeyCode::Esc.into());

    // A streamed reading must not replace the authoritative ChatGPT account read.
    chat.on_rolling_rate_limit_snapshot(snapshot(/*percent*/ 25.0));
    chat.dispatch_command(SlashCommand::Status);
    let refreshed = report(&chat).copy_text();
    insta::assert_snapshot!(
        refreshed.lines().find_map(|line| line.trim().strip_prefix("Account:")).unwrap().trim(),
        @"user@example.com (Pro 200)"
    );
    assert!(
        refreshed.contains("8% left"),
        "expected a future /status output to use refreshed cached limits, got: {refreshed}"
    );
    let AppEvent::RefreshRateLimits {
        origin: RateLimitRefreshOrigin::StatusCommand { request_id },
    } = rx.try_recv().unwrap()
    else {
        panic!("expected a second status refresh");
    };
    let mut limits = snapshot(/*percent*/ 93.0);
    limits.plan_type = Some(PlanType::Pro);
    chat.finish_status_rate_limit_refresh(request_id, vec![limits]);
    assert!(render_bottom_popup(&chat, /*width*/ 80).contains("7% left"));
}

#[tokio::test]
async fn status_command_renders_immediately_without_rate_limit_refresh() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    // A custom provider can use the saved API key through the OpenAI auth path.
    chat.config.model_provider_id = "custom".into();
    chat.config
        .model_providers
        .insert("custom".into(), chat.config.model_provider.clone());
    chat.status_account_display = Some(StatusAccountDisplay::ApiKey);
    chat.on_rolling_rate_limit_snapshot(snapshot(/*percent*/ 25.0));

    chat.dispatch_command(SlashCommand::Status);

    assert!(report(&chat).copy_text().contains("75% left"));
    assert!(
        !std::iter::from_fn(|| rx.try_recv().ok())
            .any(|event| matches!(event, AppEvent::RefreshRateLimits { .. })),
        "non-ChatGPT sessions should not request a rate-limit refresh for /status"
    );
}

#[tokio::test]
async fn status_command_uses_catalog_default_reasoning_when_config_empty() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(Some("gpt-5.5")).await;
    chat.config.model_reasoning_effort = None;

    chat.dispatch_command(SlashCommand::Status);

    let rendered = render_bottom_popup(&chat, /*width*/ 120);
    assert!(
        rendered.contains("GPT-5.5 (reasoning medium, summaries auto)"),
        "expected /status to render the catalog default reasoning effort, got: {rendered}"
    );
}

#[tokio::test]
async fn status_command_renders_native_and_foreign_instruction_sources() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    let (foreign_source, foreign_display) = if cfg!(windows) {
        (
            PathUri::parse("file:///remote/AGENTS.md").expect("POSIX instruction source"),
            "/remote/AGENTS.md",
        )
    } else {
        (
            PathUri::parse("file:///C:/remote/AGENTS.md").expect("Windows instruction source"),
            r"C:\remote\AGENTS.md",
        )
    };
    chat.instruction_source_paths = vec![
        PathUri::from_abs_path(&chat.config.cwd.join("AGENTS.md")),
        foreign_source,
    ];

    chat.dispatch_command(SlashCommand::Status);

    chat.handle_key_event(KeyEvent::from(KeyCode::Right));
    let rendered = render_bottom_popup(&chat, /*width*/ 120);
    assert!(
        rendered.contains(&format!("AGENTS.md, {foreign_display}")),
        "expected /status to show native-relative and environment-native foreign paths, got: {rendered}"
    );
    assert!(
        !rendered.contains("Agents.md  <none>"),
        "expected /status to avoid stale <none> when app-server provided instruction sources, got: {rendered}"
    );
}

#[tokio::test]
async fn status_command_overlapping_refreshes_finish_only_the_matching_report() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    set_chatgpt_auth(&mut chat);

    chat.dispatch_command(SlashCommand::Status);

    let first_request_id = match rx.try_recv() {
        Ok(AppEvent::RefreshRateLimits {
            origin: RateLimitRefreshOrigin::StatusCommand { request_id },
        }) => request_id,
        other => panic!("expected first refresh request, got {other:?}"),
    };

    chat.dispatch_command(SlashCommand::Status);
    let second = report(&chat);
    let second_request_id = match rx.try_recv() {
        Ok(AppEvent::RefreshRateLimits {
            origin: RateLimitRefreshOrigin::StatusCommand { request_id },
        }) => request_id,
        other => panic!("expected second refresh request, got {other:?}"),
    };

    assert_ne!(first_request_id, second_request_id);
    let before = second.copy_text();
    chat.finish_status_rate_limit_refresh(first_request_id, Vec::new());
    assert_eq!(before, second.copy_text());
    pretty_assertions::assert_eq!(chat.pending_status_quota.len(), 1);

    chat.finish_status_rate_limit_refresh(second_request_id, vec![snapshot(/*percent*/ 92.0)]);
    assert!(chat.pending_status_quota.is_empty());
}

#[tokio::test]
async fn account_update_rejects_stale_status_rate_limit_snapshots() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    set_chatgpt_auth(&mut chat);
    chat.dispatch_command(SlashCommand::Status);
    let request_id = match rx.try_recv() {
        Ok(AppEvent::RefreshRateLimits {
            origin: RateLimitRefreshOrigin::StatusCommand { request_id },
        }) => request_id,
        other => panic!("expected status refresh request, got {other:?}"),
    };

    chat.update_account_state(
        /*status_account_display*/ None, /*plan_type*/ None,
        /*has_chatgpt_account*/ true, /*has_codex_backend_auth*/ true,
    );
    chat.finish_status_rate_limit_refresh(request_id, vec![snapshot(/*percent*/ 92.0)]);

    assert!(chat.rate_limit_snapshots_by_limit_id.is_empty());
}

#[tokio::test]
async fn reopened_status_gets_pending_thread_usage_without_status_line() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    set_chatgpt_auth(&mut chat);
    let thread_id =
        ThreadId::from_string("019fc8ab-1fb2-7000-8000-000000000001").expect("valid thread id");
    chat.thread_id = Some(thread_id);
    chat.plan_type = Some(PlanType::Business);

    chat.dispatch_command(SlashCommand::Status);

    let first = chat.active_status.clone();
    chat.dispatch_command(SlashCommand::Status);
    assert!(first.upgrade().is_none());
    assert!(!report(&chat).copy_text().contains("Thread usage"));

    let request_id = match rx.try_recv() {
        Ok(AppEvent::RefreshThreadUsage {
            thread_id: requested_thread_id,
            request_id,
        }) => {
            assert_eq!(requested_thread_id, thread_id);
            request_id
        }
        event => panic!("expected /status to request thread usage, got {event:?}"),
    };
    drain_insert_history(&mut rx);
    assert!(chat.finish_thread_usage_refresh(
        thread_id,
        request_id,
        Ok(ThreadUsageOutcome::Available(ThreadUsage {
            native_usage_usd_micros: None,
            thread_id: thread_id.to_string(),
            estimated_usage_credits_micros: 50_000_000,
            estimated_usage_usd_micros: Some(1_820_000),
            groups: vec![
                ThreadUsageBreakdownGroup {
                    model: Some("gpt-5.4".to_string()),
                    reasoning_effort: Some("high".to_string()),
                    speed: Some("fast".to_string()),
                    estimated_usage_credits_micros: 40_000_000,
                    net_new_input_tokens: Some(80),
                    cached_input_tokens: Some(20),
                    input_tokens: Some(100),
                    output_tokens: Some(40),
                    total_tokens: Some(140),
                },
                ThreadUsageBreakdownGroup {
                    model: Some("gpt-5-mini".to_string()),
                    reasoning_effort: Some("medium".to_string()),
                    speed: Some("standard".to_string()),
                    estimated_usage_credits_micros: 10_000_000,
                    net_new_input_tokens: Some(15),
                    cached_input_tokens: Some(5),
                    input_tokens: Some(20),
                    output_tokens: Some(10),
                    total_tokens: Some(30),
                },
            ],
        })),
    ));

    let settled = report(&chat).copy_text();
    assert!(settled.contains("50 credits · ~$1.82"));
    assert!(settled.contains("GPT-5.4 80%, GPT-5 Mini 20%"));
    assert!(drain_insert_history(&mut rx).is_empty());
    chat.dispatch_command(SlashCommand::Status);
    let cell = report(&chat);
    let rendered = normalize_snapshot_paths(cell.copy_text());
    assert!(rendered.contains("50 credits · ~$1.82"));
    assert!(rendered.contains("GPT-5.4 80%, GPT-5 Mini 20%"));
    assert!(rendered.contains("Medium 20%, High 80%"));
    assert!(rendered.contains("Fast mode 80%, Standard 20%"));
    assert!(rendered.contains("120 input (25 cached) + 50 output"));
    assert!(
        rendered.find("Limits:") < rendered.find("Thread usage:"),
        "account limits should appear above the thread usage group: {rendered}"
    );
    let thread_usage = rendered
        .lines()
        .skip_while(|line| !line.contains("Thread usage:"))
        .collect::<Vec<_>>()
        .join("\n");
    assert_chatwidget_snapshot!("status_command_estimated_thread_usage", thread_usage);
}

#[tokio::test]
async fn status_command_omits_thread_usage_for_unsupported_plans() {
    for plan_type in [
        Some(PlanType::Enterprise),
        Some(PlanType::Pro),
        Some(PlanType::Edu),
        Some(PlanType::SelfServeBusinessUsageBased),
        Some(PlanType::Unknown),
        None,
    ] {
        let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
        set_chatgpt_auth(&mut chat);
        chat.thread_id = Some(ThreadId::new());
        chat.plan_type = plan_type;

        chat.dispatch_command(SlashCommand::Status);

        let rendered = report(&chat).copy_text();
        assert!(!rendered.contains("Thread usage"));
        assert!(
            !std::iter::from_fn(|| rx.try_recv().ok())
                .any(|event| matches!(event, AppEvent::RefreshThreadUsage { .. })),
            "unsupported plan {plan_type:?} must not request thread usage",
        );
    }
}

#[tokio::test]
async fn status_command_stays_visible_and_updates_after_thread_usage_retry() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    set_chatgpt_auth(&mut chat);
    let thread_id = ThreadId::new();
    chat.thread_id = Some(thread_id);
    chat.plan_type = Some(PlanType::Business);

    chat.dispatch_command(SlashCommand::Status);
    let first = chat.active_status.clone();
    assert!(!report(&chat).copy_text().contains("Thread usage"));
    let request_id = match rx.try_recv() {
        Ok(AppEvent::RefreshThreadUsage { request_id, .. }) => request_id,
        event => panic!("expected thread usage request, got {event:?}"),
    };
    while rx.try_recv().is_ok() {}
    assert!(chat.finish_thread_usage_refresh(
        thread_id,
        request_id,
        Err("thread usage temporarily unavailable".to_string()),
    ));
    assert!(drain_insert_history(&mut rx).is_empty());

    chat.dispatch_command(SlashCommand::Status);
    assert!(first.upgrade().is_none());
    let retry_request_id = match rx.try_recv() {
        Ok(AppEvent::RefreshThreadUsage { request_id, .. }) => request_id,
        event => panic!("expected thread usage retry, got {event:?}"),
    };
    assert!(chat.finish_thread_usage_refresh(
        thread_id,
        retry_request_id,
        Ok(ThreadUsageOutcome::Available(ThreadUsage {
            native_usage_usd_micros: None,
            thread_id: thread_id.to_string(),
            estimated_usage_credits_micros: 50_000_000,
            estimated_usage_usd_micros: Some(1_820_000),
            groups: Vec::new(),
        })),
    ));

    assert!(report(&chat).copy_text().contains("50 credits · ~$1.82"));
}

#[tokio::test]
async fn status_command_renders_credits_and_breakdowns_without_usd_estimate() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    set_chatgpt_auth(&mut chat);
    let thread_id = ThreadId::new();
    chat.thread_id = Some(thread_id);
    chat.plan_type = Some(PlanType::Business);

    chat.dispatch_command(SlashCommand::Status);
    let first_cell = report(&chat);
    let request_id = match rx.try_recv() {
        Ok(AppEvent::RefreshThreadUsage { request_id, .. }) => request_id,
        event => panic!("expected thread usage request, got {event:?}"),
    };
    drain_insert_history(&mut rx);
    assert!(chat.finish_thread_usage_refresh(
        thread_id,
        request_id,
        Ok(ThreadUsageOutcome::Available(ThreadUsage {
            native_usage_usd_micros: None,
            thread_id: thread_id.to_string(),
            estimated_usage_credits_micros: 50_000_000,
            estimated_usage_usd_micros: None,
            groups: vec![ThreadUsageBreakdownGroup {
                model: Some("gpt-5.4".to_string()),
                reasoning_effort: Some("high".to_string()),
                speed: Some("fast".to_string()),
                estimated_usage_credits_micros: 50_000_000,
                net_new_input_tokens: Some(80),
                cached_input_tokens: Some(20),
                input_tokens: Some(100),
                output_tokens: Some(40),
                total_tokens: Some(140),
            }],
        })),
    ));

    let first_rendered = first_cell.copy_text();
    assert!(first_rendered.contains("50 credits"));
    assert!(first_rendered.contains("GPT-5.4 100%"));
    assert!(!first_rendered.contains("~$"));
    drain_insert_history(&mut rx);
    chat.dispatch_command(SlashCommand::Status);
    let rendered = report(&chat).copy_text();
    assert!(rendered.contains("50 credits"));
    assert!(rendered.contains("GPT-5.4 100%"));
    assert!(rendered.contains("High 100%"));
    assert!(rendered.contains("Fast mode 100%"));
    assert!(rendered.contains("100 input (20 cached) + 40 output"));
    assert!(!rendered.contains("~$"));
    let thread_usage = rendered
        .lines()
        .skip_while(|line| !line.contains("Thread usage:"))
        .collect::<Vec<_>>()
        .join("\n");
    assert_chatwidget_snapshot!(
        "status_command_estimated_thread_usage_without_usd",
        thread_usage
    );
}

#[tokio::test]
async fn status_command_drops_stale_usd_when_updated_usage_has_only_credits() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    set_chatgpt_auth(&mut chat);
    let thread_id = ThreadId::new();
    chat.thread_id = Some(thread_id);
    chat.plan_type = Some(PlanType::Business);

    chat.dispatch_command(SlashCommand::Status);
    let request_id = match rx.try_recv() {
        Ok(AppEvent::RefreshThreadUsage { request_id, .. }) => request_id,
        event => panic!("expected initial thread usage request, got {event:?}"),
    };
    drain_insert_history(&mut rx);
    assert!(chat.finish_thread_usage_refresh(
        thread_id,
        request_id,
        Ok(ThreadUsageOutcome::Available(ThreadUsage {
            native_usage_usd_micros: None,
            thread_id: thread_id.to_string(),
            estimated_usage_credits_micros: 40_000_000,
            estimated_usage_usd_micros: Some(1_820_000),
            groups: Vec::new(),
        })),
    ));

    drain_insert_history(&mut rx);
    chat.dispatch_command(SlashCommand::Status);
    let cached = report(&chat).copy_text();
    assert!(cached.contains("40 credits · ~$1.82"));
    let request_id = match rx.try_recv() {
        Ok(AppEvent::RefreshThreadUsage { request_id, .. }) => request_id,
        event => panic!("expected refreshed thread usage request, got {event:?}"),
    };
    drain_insert_history(&mut rx);
    assert!(chat.finish_thread_usage_refresh(
        thread_id,
        request_id,
        Ok(ThreadUsageOutcome::Available(ThreadUsage {
            native_usage_usd_micros: None,
            thread_id: thread_id.to_string(),
            estimated_usage_credits_micros: 50_000_000,
            estimated_usage_usd_micros: None,
            groups: Vec::new(),
        })),
    ));

    drain_insert_history(&mut rx);
    chat.dispatch_command(SlashCommand::Status);
    let refreshed = report(&chat).copy_text();
    assert!(refreshed.contains("50 credits"));
    assert!(!refreshed.contains("~$1.82"));
}

#[tokio::test]
async fn status_command_requests_thread_usage_for_remote_connection_metadata() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_id = Some(ThreadId::new());
    chat.update_account_state(
        /*status_account_display*/ None,
        Some(PlanType::Business),
        /*has_chatgpt_account*/ false,
        /*has_codex_backend_auth*/ true,
    );
    chat.remote_connection = Some(crate::status::remote_connection::RemoteConnectionStatus {
        address: "wss://remote.example.com".to_string(),
        version: Some("v1.0.0".to_string()),
        is_local_daemon: false,
        is_managed_daemon: false,
    });

    chat.dispatch_command(SlashCommand::Status);

    assert_matches!(rx.try_recv(), Ok(AppEvent::RefreshThreadUsage { .. }));
}

#[tokio::test]
async fn status_command_requests_thread_usage_with_backend_only_authentication() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_id = Some(ThreadId::new());
    chat.update_account_state(
        /*status_account_display*/ None,
        Some(PlanType::Business),
        /*has_chatgpt_account*/ false,
        /*has_codex_backend_auth*/ true,
    );
    assert!(!chat.has_chatgpt_account());
    assert!(chat.has_codex_backend_auth());
    chat.dispatch_command(SlashCommand::Status);

    assert_matches!(rx.try_recv(), Ok(AppEvent::RefreshThreadUsage { .. }));
}

#[tokio::test]
async fn account_change_dismisses_status_during_usage_refresh() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    set_chatgpt_auth(&mut chat);
    let thread_id = ThreadId::new();
    chat.thread_id = Some(thread_id);
    chat.plan_type = Some(PlanType::Business);

    chat.dispatch_command(SlashCommand::Status);
    let request_id = match rx.try_recv() {
        Ok(AppEvent::RefreshThreadUsage { request_id, .. }) => request_id,
        event => panic!("expected thread usage request, got {event:?}"),
    };
    drain_insert_history(&mut rx);

    chat.handle_key_event(KeyCode::Down.into());
    chat.update_account_state(
        /*status_account_display*/ None, /*plan_type*/ None,
        /*has_chatgpt_account*/ false, /*has_codex_backend_auth*/ false,
    );

    assert!(chat.active_status.upgrade().is_none());
    assert!(chat.bottom_pane.no_modal_or_popup_active());
    assert!(!chat.finish_thread_usage_refresh(
        thread_id,
        request_id,
        Ok(ThreadUsageOutcome::Available(ThreadUsage {
            native_usage_usd_micros: None,
            thread_id: thread_id.to_string(),
            estimated_usage_credits_micros: 50_000_000,
            estimated_usage_usd_micros: Some(1_820_000),
            groups: Vec::new(),
        })),
    ));
    assert!(drain_insert_history(&mut rx).is_empty());
}

#[tokio::test]
async fn thread_change_dismisses_status_during_usage_refresh() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    set_chatgpt_auth(&mut chat);
    let thread_id = ThreadId::new();
    chat.thread_id = Some(thread_id);
    chat.plan_type = Some(PlanType::Business);

    chat.dispatch_command(SlashCommand::Status);
    let request_id = match rx.try_recv() {
        Ok(AppEvent::RefreshThreadUsage { request_id, .. }) => request_id,
        event => panic!("expected thread usage request, got {event:?}"),
    };
    drain_insert_history(&mut rx);

    chat.handle_thread_session_quiet(super::app_server::configured_thread_session(ThreadId::new()));
    assert!(!render_bottom_popup(&chat, /*width*/ 80).contains("Session status"));
    drain_insert_history(&mut rx);

    assert!(!chat.finish_thread_usage_refresh(
        thread_id,
        request_id,
        Ok(ThreadUsageOutcome::Available(ThreadUsage {
            native_usage_usd_micros: None,
            thread_id: thread_id.to_string(),
            estimated_usage_credits_micros: 50_000_000,
            estimated_usage_usd_micros: Some(1_820_000),
            groups: Vec::new(),
        })),
    ));
    assert!(drain_insert_history(&mut rx).is_empty());
}

#[tokio::test]
async fn status_modal_selects_and_copies_fields_through_an_active_turn() {
    use crate::clipboard_copy::CopyFormat;
    use crate::clipboard_copy::CopyStatus;

    let (mut chat, mut events, mut ops) = make_chatwidget_manual(Some("gpt-5.5")).await;
    let id = "019fc8ab-1fb2-7000-8000-000000000001";
    chat.thread_id = Some(ThreadId::from_string(id).unwrap());
    chat.thread_name = Some("Investigate request status".into());
    chat.config.cwd = test_path_buf("/tmp/project").abs();
    chat.token_info = Some(make_token_info(
        /*total_tokens*/ 172_000, /*context_window*/ 258_000,
    ));
    chat.on_rolling_rate_limit_snapshot(snapshot(/*percent*/ 8.0));
    chat.insert_str("current draft");
    chat.dispatch_command(SlashCommand::Status);
    let render = |chat: &ChatWidget, width| {
        normalize_snapshot_paths(
            render_bottom_popup(chat, width).replace(crate::version::CODEX_CLI_VERSION, "VERSION"),
        )
    };
    let open = render(&chat, 80);
    chat.handle_key_event(KeyCode::Enter.into());
    assert!(events.try_recv().is_err());
    chat.handle_key_event(KeyCode::Char('j').into());
    let first = render(&chat, 80);
    chat.handle_key_event(KeyCode::Up.into());
    let last = render(&chat, 80);
    chat.handle_key_event(KeyCode::Down.into());
    assert_eq!(render(&chat, 80), first);
    for (key, expected) in [
        (KeyCode::Down, &first),
        (KeyCode::Up, &last),
        (KeyCode::Char('k'), &last),
    ] {
        chat.handle_key_event(KeyCode::Right.into());
        chat.handle_key_event(KeyCode::Left.into());
        assert_eq!(render(&chat, 80), open);
        chat.handle_key_event(key.into());
        assert_eq!(&render(&chat, 80), expected);
    }
    assert_chatwidget_snapshot!(
        "status_modal_overview",
        format!("Open\n{open}\n\nFirst j or ↓\n{first}\n\nFirst k or ↑\n{last}")
    );
    chat.handle_key_event(KeyCode::Char('k').into());
    chat.handle_key_event(KeyCode::Enter.into());
    assert_matches!(
        events.try_recv(), Ok(AppEvent::CopySelection { text, .. })
            if text.as_ref() == "35% left (172K used / 258K)"
    );
    chat.handle_key_event(KeyCode::Right.into());
    assert_chatwidget_snapshot!("status_modal_configuration", render(&chat, 80));
    chat.handle_key_event(KeyCode::Right.into());
    let session = render(&chat, 80);
    assert_chatwidget_snapshot!("status_modal_session", session);
    chat.handle_key_event(KeyCode::Char('u').into());
    assert_matches!(
        events.try_recv(), Ok(AppEvent::OpenUrlInBrowser { url })
            if Some(url.as_str()) == report(&chat).usage_url()
    );
    assert_eq!(render(&chat, 80), session);

    chat.transcript
        .record_agent_markdown("A reply".into(), "A reply".into());
    chat.handle_key_event(KeyCode::Char('j').into());
    chat.handle_key_event(KeyCode::Enter.into());
    assert_matches!(
        events.try_recv(), Ok(AppEvent::CopySelection { label, text, feedback: Some(_), format: CopyFormat::PlainText })
            if label == "Thread name" && text.as_ref() == "Investigate request status"
    );
    chat.handle_key_event(KeyCode::Char('k').into());
    chat.handle_key_event(KeyCode::Enter.into());
    let AppEvent::CopySelection {
        text,
        label,
        format,
        feedback: Some(feedback),
    } = events.try_recv().unwrap()
    else {
        panic!("expected the ID");
    };
    assert_eq!((text.as_ref(), format), (id, CopyFormat::PlainText));
    chat.report_copy_result(&label, &Ok(CopyStatus::Pending(1)), Some(feedback.clone()));
    assert!(render(&chat, 80).contains("Copying Session"));
    chat.finish_clipboard(
        &(1, Ok(CopyStatus::Confirmed)),
        /*composer_visible*/ false,
    );
    assert!(render(&chat, 80).contains("Copied Session"));
    chat.report_copy_result(&label, &Ok(CopyStatus::Unconfirmed), Some(feedback.clone()));
    assert!(render(&chat, 44).contains("Sent Session · try pasting"));
    chat.report_copy_result(&label, &Ok(CopyStatus::Pending(2)), Some(feedback));
    chat.bottom_pane.set_task_running(/*running*/ true);
    let running = render(&chat, 80);
    assert!(
        running.contains("Working") && !running.contains("to interrupt"),
        "{running}"
    );
    chat.handle_key_event(KeyCode::Esc.into());
    assert!(chat.bottom_pane.is_task_running());
    assert!(chat.bottom_pane.no_modal_or_popup_active());
    assert_eq!(chat.composer_text_with_pending(), "current draft");
    chat.dispatch_command(SlashCommand::Status);
    chat.finish_clipboard(
        &(2, Err("late error".into())),
        /*composer_visible*/ false,
    );
    assert!(!render(&chat, 80).contains("late error"));
    assert!(drain_insert_history(&mut events).is_empty());
    assert!(ops.try_recv().is_err());
}

#[tokio::test]
async fn status_modal_fits_the_tallest_tab_and_scrolls_only_in_a_short_pane() {
    let (mut chat, mut events, _ops) = make_chatwidget_manual(Some("gpt-5.5")).await;
    chat.config.cwd = test_path_buf("/tmp/project").abs();
    chat.thread_name = Some(
        "Investigate why the task queue pauses when a client reconnects and how to resume pending work without starting duplicate jobs".into()
    );
    chat.insert_str("/status");
    chat.handle_key_event(KeyCode::Enter.into());
    let overview = render_bottom_popup(&chat, /*width*/ 32);
    chat.handle_key_event(KeyCode::Left.into());
    let tall = render_bottom_popup(&chat, /*width*/ 32);
    let short =
        |chat: &ChatWidget| render_bottom_popup_at_size(chat, /*width*/ 32, /*height*/ 9);
    chat.handle_key_event(KeyCode::Down.into());
    let top = short(&chat);
    chat.handle_key_event(KeyCode::PageDown.into());
    let middle = short(&chat);
    chat.handle_key_event(KeyCode::Enter.into());
    let event = std::iter::from_fn(|| events.try_recv().ok())
        .find(|event| matches!(event, AppEvent::CopySelection { .. }));
    assert_matches!(event, Some(AppEvent::CopySelection { text, .. }) if Some(text.as_ref()) == chat.thread_name.as_deref());
    chat.handle_key_event(KeyCode::Down.into());
    let bottom = short(&chat);
    chat.handle_key_event(KeyCode::Home.into());
    assert_eq!(short(&chat), top);
    chat.handle_key_event(KeyCode::End.into());
    assert_eq!(short(&chat), bottom);
    assert_chatwidget_snapshot!(
        "status_modal_scrolled_narrow",
        format!("Overview\n{overview}\n\nSession\n{tall}\n\nShort, top\n{top}\n\nPage down\n{middle}\n\nEnd\n{bottom}")
            .replace(crate::version::CODEX_CLI_VERSION, "VERSION")
    );
    assert!(render_bottom_popup(&chat, /*width*/ 80).contains("› Collaboration mode"));
    assert_eq!(short(&chat), bottom);
    chat.handle_key_event(KeyCode::PageUp.into());
    chat.handle_key_event(KeyCode::Enter.into());
    chat.handle_key_event(KeyCode::Esc.into());
    assert!(chat.bottom_pane.no_modal_or_popup_active());
    assert!(
        !std::iter::from_fn(|| events.try_recv().ok()).any(|event| matches!(
            event,
            AppEvent::FollowTranscript
                | AppEvent::InsertHistoryCell(_)
                | AppEvent::CopySelection { .. }
        ))
    );
}

#[tokio::test]
async fn status_modal_yields_shortcuts_to_custom_tab_keys() {
    let (mut chat, mut events, _ops) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_id = Some(ThreadId::new());
    let mut keymap = crate::keymap::RuntimeKeymap::defaults();
    keymap.list.move_right = vec![
        key_hint::plain(KeyCode::Char('i')),
        key_hint::plain(KeyCode::Char('u')),
    ];
    keymap.list.move_left = vec![key_hint::plain(KeyCode::Char('c'))];
    keymap.list.move_down = vec![key_hint::plain(KeyCode::Char('n'))];
    keymap.list.move_up = vec![key_hint::plain(KeyCode::Char('p'))];
    keymap.list.accept = vec![key_hint::plain(KeyCode::Char('y'))];
    chat.bottom_pane.set_keymap_bindings(&keymap);
    chat.dispatch_command(SlashCommand::Status);

    let overview = render_bottom_popup(&chat, /*width*/ 80);
    assert!(
        overview.contains("c/i tabs · p/n select · a copy all"),
        "{overview}"
    );
    assert!(overview.contains("usage settings") && !overview.contains("u usage"));
    chat.handle_key_event(KeyCode::Char('i').into());
    assert!(render_bottom_popup(&chat, /*width*/ 80).contains("Directory:"));
    chat.handle_key_event(KeyCode::Char('c').into());
    assert_eq!(render_bottom_popup(&chat, /*width*/ 80), overview);
    chat.handle_key_event(KeyCode::Char('u').into());
    assert!(render_bottom_popup(&chat, /*width*/ 80).contains("Directory:"));
    assert!(
        !std::iter::from_fn(|| events.try_recv().ok()).any(|event| matches!(
            event,
            AppEvent::CopySelection { .. } | AppEvent::OpenUrlInBrowser { .. }
        ))
    );
    chat.handle_key_event(KeyCode::Char('a').into());
    assert_matches!(events.try_recv(), Ok(AppEvent::CopySelection { text, .. }) if text.as_ref() == report(&chat).copy_text());
    chat.handle_key_event(KeyCode::Char('n').into());
    assert!(render_bottom_popup(&chat, /*width*/ 80).contains("y copy"));
    chat.handle_key_event(KeyCode::Char('y').into());
    assert_matches!(events.try_recv(), Ok(AppEvent::CopySelection { label, .. }) if label == "Model");
}

#[tokio::test]
async fn quota_selection_follows_its_bucket_and_window_when_the_report_changes() {
    let (mut chat, mut events, _ops) = make_chatwidget_manual(/*model_override*/ None).await;
    set_chatgpt_auth(&mut chat);
    let mut extra = snapshot(/*percent*/ 10.0);
    extra.limit_id = Some("extra".into());
    chat.on_rate_limit_snapshot(Some(extra));
    let request = uuid::Uuid::new_v4();
    chat.show_status(Some(request));
    chat.handle_key_event(KeyCode::Up.into());
    // The selected primary window gets a group heading and a sibling. Both buckets
    // now have the same primary label, and the ordinary bucket sorts first.
    let mut extra = snapshot(/*percent*/ 33.0);
    extra.limit_id = Some("extra".into());
    extra.secondary = snapshot(/*percent*/ 24.0).primary;
    chat.finish_status_rate_limit_refresh(request, vec![snapshot(/*percent*/ 15.0), extra]);
    chat.handle_key_event(KeyCode::Enter.into());
    assert_matches!(events.try_recv(), Ok(AppEvent::CopySelection { text, .. }) if text.as_ref() == "67% left");
    chat.handle_key_event(KeyCode::Up.into());
    chat.handle_key_event(KeyCode::Enter.into());
    assert_matches!(events.try_recv(), Ok(AppEvent::CopySelection { text, .. }) if text.as_ref() == "85% left");

    let request = uuid::Uuid::new_v4();
    chat.show_status(Some(request));
    chat.handle_key_event(KeyCode::Up.into());
    let mut single = snapshot(/*percent*/ 33.0);
    single.limit_id = Some("extra".into());
    chat.finish_status_rate_limit_refresh(request, vec![single]);
    chat.handle_key_event(KeyCode::Enter.into());
    assert!(events.try_recv().is_err());
    assert!(!render_bottom_popup(&chat, /*width*/ 80).contains("enter copy"));
}
