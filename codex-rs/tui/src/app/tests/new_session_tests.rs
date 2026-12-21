//! Replacement starts use server defaults and preserve the current task on failure.

use super::*;
use crate::app::backend_sessions::BackendSessions;
use crate::app::session_lifecycle::FreshSessionStart;
use crate::app_server_session::AppServerSessionEvent;
use codex_app_server_protocol::SkillMetadata;
use codex_app_server_protocol::SkillScope;
use codex_app_server_protocol::SkillsListEntry;
use codex_app_server_protocol::ThreadStatus;
use codex_config::types::HistoryPersistence;
use codex_utils_path_uri::PathUri;
use core_test_support::context_snapshot;
use core_test_support::context_snapshot::ContextSnapshotOptions;
use core_test_support::responses;
use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyModifiers;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn session_lookup_distinguishes_missing_and_unreadable_rollouts() -> color_eyre::Result<()> {
    use crate::resume_picker::SessionPickerAction;

    let (mut app, mut events, _op_rx) = make_test_app_with_channels().await;
    let config = &app.config;
    let id = crate::tests::write_session_rollout(
        config.codex_home.as_path(),
        "2025-01-02T10-00-00",
        "2025-01-02T10:00:00Z",
        "saved session",
        &config.model_provider_id,
        config.cwd.as_path(),
    )?;
    let mut server = crate::start_embedded_app_server_for_picker(config).await?;
    let mut lookup = async |action, id: ThreadId| {
        crate::lookup_session_target_with_app_server(action, &mut server, config, &id.to_string())
            .await
    };
    let missing = lookup(SessionPickerAction::Resume, ThreadId::new()).await?;
    assert!(missing.is_none());

    let target = lookup(SessionPickerAction::Resume, id)
        .await?
        .expect("saved session");
    let path = target.path.expect("saved session has a rollout");
    std::fs::write(&path, "")?;
    let err = lookup(SessionPickerAction::Fork, id)
        .await
        .expect_err("unreadable session metadata");
    let message = err.to_string().replace(path.to_str().unwrap(), "<rollout>");
    insta::assert_snapshot!(message, @"thread/read failed: failed to read thread: thread-store internal error: failed to read session metadata <rollout>: rollout at <rollout> is empty (code -32603)");

    let current = ThreadId::new();
    app.bind_thread_view(Some(current));
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let control = app
        .handle_event(
            &mut tui,
            &mut server,
            AppEvent::ResumeSessionByIdOrName(id.to_string()),
        )
        .await?;
    assert!(matches!(control, AppRunControl::Continue));
    assert_eq!(app.active_thread_id(), Some(current));
    assert!(next_history_message(&mut events).contains("thread/read failed"));
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn interactive_named_resume_waits_for_the_source_turn_and_keeps_approvals_live() -> Result<()>
{
    // With a remembered directory the first interactive step is folder consent.
    for settings in ["", "[tui]\nresume_cwd = 'session'\n"] {
        let (mut app, mut events, _ops) = make_test_app_with_channels().await;
        std::fs::write(&app.local_settings.user_config_path, settings)?;
        let destination = tempdir()?;
        crate::legacy_core::config::set_project_trust_level(
            app.config.codex_home.as_path(),
            destination.path(),
            codex_protocol::config_types::TrustLevel::Untrusted,
        )
        .map_err(std::io::Error::other)?;
        let id = crate::tests::write_session_rollout(
            app.config.codex_home.as_path(),
            "2025-01-02T10-00-00",
            "2025-01-02T10:00:00Z",
            "saved session",
            &app.config.model_provider_id,
            destination.path(),
        )?;
        let mut server = crate::start_embedded_app_server_for_picker(&app.config).await?;
        let mut tui = crate::tui::test_support::make_test_tui()?;
        let source = ThreadId::new();
        app.configure_test_session_quiet(test_thread_session(source, app.config.cwd.to_path_buf()));
        app.chat_widget.handle_server_notification(
            turn_started_notification(source, "turn"),
            /*replay_kind*/ None,
        );
        app.chat_widget.insert_str("another draft");
        let resume = AppEvent::ResumeSessionByIdOrName(id.to_string());
        Box::pin(app.handle_event(&mut tui, &mut server, resume)).await?;
        assert_eq!(
            app.chat_widget.thread_id(),
            Some(source),
            "settings {settings:?}"
        );
        assert_eq!(
            app.chat_widget.queued_user_message_texts(),
            [format!("/resume {id}")]
        );
        let rendered = render_bottom_popup(&app.chat_widget, /*width*/ 100);
        let queued = rendered
            .lines()
            .find(|line| line.contains("/resume"))
            .expect("queued resume is visible")
            .trim()
            .replace(&id.to_string(), "<target>");
        insta::allow_duplicates! {
            insta::assert_snapshot!(queued, @"↳ /resume <target>");
        }

        assert!(app.chat_widget.queue_user_message_with_options(
            "later message".into(),
            crate::bottom_pane::QueuedInputAction::Plain,
            Vec::new(),
        ));
        let request = exec_approval_request(source, "turn", "call", /*approval_id*/ None);
        app.threads
            .pending_app_server_requests
            .note_server_request(&request);
        app.handle_thread_event_now(ThreadBufferedEvent::Request(Box::new(request)));
        assert!(app.chat_widget.has_active_view());
        app.chat_widget.handle_key_event(KeyCode::Char('y').into());
        let response =
            std::iter::from_fn(|| events.try_recv().ok()).find_map(|event| match event {
                AppEvent::SubmitThreadOp { thread_id, .. } => Some(thread_id),
                _ => None,
            });
        assert_eq!(response, Some(source));
        app.chat_widget.handle_server_notification(
            turn_completed_notification(source, "turn", TurnStatus::Completed),
            /*replay_kind*/ None,
        );
        let mut attempts = Vec::new();
        while let Ok(event) = events.try_recv() {
            match event {
                AppEvent::ResumeSessionByIdOrName(target) => {
                    attempts.push(target);
                    assert!(!app.chat_widget.maybe_send_next_queued_input());
                }
                // No switch on cancellation. Let the scoped release reach the original chat.
                release @ AppEvent::ResumeQueuedInput(_) => {
                    Box::pin(app.handle_event(&mut tui, &mut server, release)).await?;
                }
                _ => {}
            }
        }
        assert_eq!(attempts, [id.to_string()]);
        assert!(app.chat_widget.queued_user_message_texts().is_empty());
        assert_eq!(
            app.chat_widget.composer_text_with_pending(),
            "another draft"
        );
        server.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn cloud_resume_by_id_points_to_picker_for_unopened_chat() -> Result<()> {
    let (mut app, mut events, _ops) = make_test_app_with_channels().await;
    let (client, mut commands, _events) =
        codex_app_server_client::CloudClient::channel(/*capacity*/ 1);
    let mut server = AppServerSession::new(
        crate::backend_id::BackendId::new(),
        codex_app_server_client::AppServerClient::Cloud(client),
        crate::ThreadParamsMode::Cloud,
    );
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let event = AppEvent::ResumeSessionByIdOrName(ThreadId::new().to_string());
    let (control, ()) = tokio::join!(app.handle_event(&mut tui, &mut server, event), async {
        let command = commands.recv().await.expect("thread/read");
        command
            .response
            .send(Ok(Err(JSONRPCErrorError {
                code: -32000,
                message: "Open this cloud conversation before reading its transcript.".into(),
                data: None,
            })))
            .unwrap();
    });
    assert!(matches!(control?, AppRunControl::Continue));
    insta::assert_snapshot!(next_history_message(&mut events), @"■ Run /resume without an ID and select the Cloud chat from the picker.");
    Ok(())
}

#[tokio::test]
async fn new_and_resumed_sessions_use_quota_for_the_active_provider() -> Result<()> {
    let (mut app, mut events, _ops) = make_test_app_with_channels().await;
    crate::chatwidget::tests::helpers::set_fast_mode_test_catalog_for_models(
        &mut app.chat_widget,
        "gpt-5.5",
        "gpt-5.6-terra",
    );
    app.model_catalog = app.chat_widget.model_catalog();
    let home = tempdir()?;
    let mut server_config = app.config.clone();
    server_config.codex_home = home.path().abs();
    server_config.sqlite = SqliteConfig::new_for_testing(home.path().abs());
    server_config.cli_auth_credentials_store_mode = codex_login::AuthCredentialsStoreMode::File;
    app_test_support::write_chatgpt_auth(
        home.path(),
        app_test_support::ChatGptAuthFixture::new("test-token")
            .email("user@example.com")
            .plan_type("pro"),
        codex_login::AuthCredentialsStoreMode::File,
    )
    .expect("write synthetic auth");
    let backend = wiremock::MockServer::start().await;
    let catalog_path = home.path().join("models.json");
    std::fs::write(
        &catalog_path,
        serde_json::to_vec(&codex_models_manager::bundled_models_response()?)?,
    )?;
    std::fs::write(
        home.path().join("config.toml"),
        format!(
            r#"
model_provider = 'amazon-bedrock'
model = 'gpt-5.5'
cli_auth_credentials_store = 'file'
chatgpt_base_url = '{url}'
model_catalog_json = {catalog_path:?}
features.apps = true

[model_providers.alt]
name = 'Alt'
wire_api = 'responses'
requires_openai_auth = true

[model_providers.custom]
name = 'Custom'
requires_openai_auth = false

[model_providers.gateway]
name = 'Gateway'
base_url = '{url}/v1'
usage_url = '{url}/v1/usage/me'
experimental_bearer_token = 'fake-provider-token'
"#,
            url = backend.uri(),
        ),
    )?;
    let (mut server, requests, proxy) =
        Box::pin(session_lifecycle_requests::start_recording_remote_app_server(&server_config))
            .await?;
    app.chat_widget.thread_params_mode = server.thread_params_mode();
    app.bind_test_backend(server.backend_id());
    app.app_server_target = AppServerTarget::Remote {
        endpoint: crate::resolve_remote_addr("ws://127.0.0.1:4500")?,
    };
    let mut tui = crate::tui::test_support::make_test_tui()?;
    super::backend_banner_recovery_tests::mock_account_usage(/*used*/ 91)
        // Six reset reads, one replay-only poll, and one read from the parked alt thread.
        .expect(/*r*/ 8)
        .mount(&backend)
        .await;
    wiremock::Mock::given(wiremock::matchers::path("/v1/usage/me"))
        .respond_with(wiremock::ResponseTemplate::new(/*s*/ 404))
        .expect(/*r*/ 1)
        .mount(&backend)
        .await;
    for (provider, saved_providers) in [
        ("amazon-bedrock", &[][..]),
        ("openai", &[]),
        ("alt", &[]),
        (
            "openai",
            &[
                ("custom", false),
                ("gateway", false),
                ("alt", true),
                ("alt", true),
                ("alt", false),
                ("openai", true),
            ],
        ),
        ("amazon-bedrock", &[]),
        ("custom", &[("openai", true)]),
        ("gateway", &[("openai", true)]),
    ] {
        if app.chat_widget.config_ref().model_provider_id == "alt" {
            Box::pin(app.archive_current_thread(&mut tui, &mut server)).await?;
            assert!(app.active_thread_id().is_none());
            app.handle_app_server_event(
                &server,
                codex_app_server_client::AppServerEvent::ServerNotification(Box::new(
                    ServerNotification::AccountUpdated(
                        codex_app_server_protocol::AccountUpdatedNotification {
                            reason: None,
                            auth_mode: Some(codex_app_server_protocol::AuthMode::Chatgpt),
                            plan_type: Some(codex_protocol::account::PlanType::Pro),
                        },
                    ),
                )),
            )
            .await;
        }
        let mut snapshot = super::rate_limits::rate_limit_snapshot(
            /*used_percent*/ 90, /*rate_limit_reached_type*/ None,
            /*spend_control_reached*/ None,
        );
        snapshot.credits = None;
        snapshot.plan_type = Some(codex_protocol::account::PlanType::Business);
        app.chat_widget
            .on_rate_limit_snapshot(Some(snapshot.clone()));
        if provider == "alt" {
            assert!(app.chat_widget.usage_notice(/*width*/ 100).is_some());
            app.chat_widget
                .update_backend_banner(&super::backend_banner_fallback_tests::fallback_response());
            assert!(app.chat_widget.backend_banner_fallback().is_some());
        }
        let (request_id, hard_stop_generation) = app
            .rate_limit_refresh_state
            .start(
                RateLimitRefreshOrigin::Recovery,
                &mut app.rate_limit_hard_stop_generation,
            )
            .expect("start quota recovery on the previous provider");
        crate::config_update::write_config_batch(
            server.request_handle(),
            vec![crate::config_update::replace_config_value(
                "model_provider",
                provider.into(),
            )],
        )
        .await?;
        Box::pin(app.start_fresh_session(
            &mut tui,
            &mut server,
            FreshSessionStart::PreserveCurrentView(None),
            /*initial_user_message*/ None,
            /*new_thread_name*/ None,
        ))
        .await;
        app.drain_active_thread_events(&mut tui).await?;
        if provider == "alt" {
            assert!(
                app.rate_limit_refresh_state
                    .poll_deadline(std::time::Duration::ZERO)
                    .is_some(),
                "the new provider can poll before the old recovery reply"
            );
            app.apply_backend_banner_fallback(&mut server).await;
            assert_eq!(app.chat_widget.current_model(), "gpt-5.5");
            assert!(app.chat_widget.usage_notice(/*width*/ 100).is_none());
        }
        let state = serde_json::to_value(app.chat_widget.statusline_state())?;
        assert_eq!(state["account"]["rate_limits"], serde_json::json!([]));
        let late_read = AppEvent::RateLimitsLoaded {
            request_id,
            origin: RateLimitRefreshOrigin::Recovery,
            hard_stop_generation,
            source: RateLimitSource::Account,
            result: Ok(super::rate_limits::account_rate_limits_response(snapshot)),
        };
        Box::pin(app.handle_event(&mut tui, &mut server, late_read)).await?;
        let state = serde_json::to_value(app.chat_widget.statusline_state())?;
        assert_eq!(state["account"]["rate_limits"], serde_json::json!([]));
        let chatgpt = matches!(provider, "openai" | "alt");
        if provider == "amazon-bedrock" {
            assert_eq!(app.rate_limit_source(), None);
        }
        assert_eq!(
            (
                app.chat_widget.config_ref().model_provider_id.as_str(),
                app.chat_widget.has_chatgpt_account(),
                app.chat_widget.has_codex_backend_auth(),
                app.chat_widget.requires_openai_auth,
                app.chat_widget.current_plan_type()
            ),
            (
                provider,
                chatgpt,
                chatgpt,
                chatgpt,
                chatgpt.then_some(codex_protocol::account::PlanType::Pro)
            )
        );
        // Resume saved chats without changing the server default or its login.
        let mut saved_alt = None;
        for &(provider, shares_quota) in saved_providers {
            server_config.model_provider_id = provider.into();
            let id = if provider == "alt" && !shares_quota {
                let id = saved_alt.unwrap();
                let key = server.backend_id().thread(id);
                let view = app.thread_views.get(key).unwrap();
                assert!(matches!(view.parked, Some(ParkedView::Root(_))));
                crate::config_update::write_config_batch(
                    server.request_handle(),
                    vec![crate::config_update::replace_config_value(
                        "model_providers.alt.requires_openai_auth",
                        false.into(),
                    )],
                )
                .await?;
                id
            } else {
                create_history_rollout(&server_config, ThreadHistoryMode::Legacy, "Saved chat")?
            };
            let resume = AppEvent::ResumeSessionByIdOrName(id.to_string());
            Box::pin(app.handle_event(&mut tui, &mut server, resume)).await?;
            app.drain_active_thread_events(&mut tui).await?;
            drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
            if provider == "alt" && saved_alt.is_none() {
                saved_alt = Some(id);
                let overview = &mut app.threads.overview;
                overview.dispatched_requests.entry(id).or_default();
            }
            assert_eq!(app.chat_widget.quota_provider_id(), provider);
            assert_eq!(app.chat_widget.has_chatgpt_account(), chatgpt);
            let expected_source = if shares_quota {
                chatgpt.then_some(RateLimitSource::Account)
            } else {
                Some(RateLimitSource::Provider {
                    thread_id: id,
                    provider_id: provider.into(),
                })
            };
            assert_eq!(app.rate_limit_source(), expected_source);
            if !chatgpt {
                assert_eq!(app.rate_limit_poll_deadline(), None);
                continue;
            }
            if !shares_quota {
                let request_id = uuid::Uuid::new_v4();
                app.chat_widget.show_status(Some(request_id));
                app.refresh_rate_limits(
                    &server,
                    RateLimitRefreshOrigin::StatusCommand { request_id },
                );
                let read =
                    super::backend_banner_recovery_tests::next_rate_limits_loaded(&mut events)
                        .await?;
                assert_matches!(&read, AppEvent::RateLimitsLoaded { result: Err(_), .. });
                Box::pin(app.handle_event(&mut tui, &mut server, read)).await?;
                let params = recorded_params(&requests, "account/rateLimits/read");
                assert_eq!(params.last().unwrap()["threadId"], id.to_string());
                // Only custom reports usageUnavailable. The gateway returns HTTP 404 and the
                // parked alt thread retains its old account route. Neither response is spend.
                assert_eq!(
                    app.rate_limit_poll_deadline().is_some(),
                    matches!(provider, "gateway" | "alt"),
                    "{provider}"
                );
                let card = render_bottom_popup(&app.chat_widget, /*width*/ 120);
                assert!(!card.contains("Monthly spend"), "{card}");
                assert!(!card.contains("chatgpt.com/settings/usage"), "{card}");
                app.chat_widget
                    .handle_key_event(KeyEvent::from(KeyCode::Esc));
            }
            // Reset credits belong to the account even when the active provider has its own quota.
            let origin = RateLimitRefreshOrigin::ResetPicker {
                request_id: app.chat_widget.show_rate_limit_reset_loading_popup(),
            };
            app.refresh_rate_limits(&server, origin);
            let read =
                super::backend_banner_recovery_tests::next_rate_limits_loaded(&mut events).await?;
            assert_matches!(
                &read,
                AppEvent::RateLimitsLoaded {
                    source: RateLimitSource::Account,
                    result: Ok(_),
                    ..
                }
            );
            Box::pin(app.handle_event(&mut tui, &mut server, read)).await?;
            let params = recorded_params(&requests, "account/rateLimits/read");
            assert_eq!(
                params.last().unwrap()["threadId"],
                serde_json::json!(shares_quota.then_some(id))
            );
            let picker = render_bottom_popup(&app.chat_widget, /*width*/ 100);
            assert!(
                picker.contains("1 usage limit reset available."),
                "{picker}"
            );
            assert_eq!(
                app.chat_widget.usage_notice(/*width*/ 100).is_some(),
                shares_quota
            );
            if provider == "openai" {
                app.ensure_thread_channel(id).mark_replay_only();
                app.refresh_rate_limits(&server, RateLimitRefreshOrigin::Periodic);
                let read =
                    super::backend_banner_recovery_tests::next_rate_limits_loaded(&mut events)
                        .await?;
                assert_matches!(&read, AppEvent::RateLimitsLoaded { result: Ok(_), .. });
                Box::pin(app.handle_event(&mut tui, &mut server, read)).await?;
                let params = recorded_params(&requests, "account/rateLimits/read");
                assert_eq!(params.last().unwrap()["threadId"], serde_json::Value::Null);
            }
            app.chat_widget.handle_key_event(KeyCode::Esc.into());
        }
    }
    server.shutdown().await?;
    proxy.await??;
    Ok(())
}

#[tokio::test]
async fn cloud_fresh_session_refreshes_account_without_project_config() -> Result<()> {
    use crate::app::session_lifecycle::PreparedFreshSession;
    use crate::app::session_lifecycle::ThreadAttachPresentation;
    use codex_app_server_client::AppServerClient;
    use codex_app_server_client::CloudClient;
    use codex_app_server_client::CloudOperation;

    // Either a pending provider change or a different resolved provider refreshes the account.
    for (provider, provider_may_have_changed) in [("openai", true), ("cloud-provider", false)] {
        let (mut app, mut events, _ops) = make_test_app_with_channels().await;
        app.app_server_target = AppServerTarget::Cloud;
        app.local_settings.tui.show_tooltips = false;
        if provider_may_have_changed {
            *app.model_catalog.provider_write.lock().await =
                crate::model_catalog::ProviderChange::Unconfirmed;
        }
        let id = ThreadId::new();
        let mut session = test_thread_session(id, app.config.cwd.to_path_buf());
        session.model_provider_id = provider.into();
        let prepared = PreparedFreshSession {
            provider_fallback: None,
            provider_warning: None,
            thread: Box::new(crate::app::agents_overview::tests::overview_thread(
                id,
                /*parent_thread_id*/ None,
                "",
                ThreadStatus::Idle,
            )),
            started: AppServerStartedThread {
                session,
                turns: Vec::new(),
                blocks_direct_input: false,
                task_tools_available: false,
            },
            config: app.config.clone(),
            local_settings: app.local_settings.clone(),
            saved_cloud_environment: None,
        };
        let (client, mut commands, _server_events) = CloudClient::channel(/*capacity*/ 1);
        let mut server = AppServerSession::new(
            crate::backend_id::BackendId::new(),
            AppServerClient::Cloud(client),
            crate::ThreadParamsMode::Cloud,
        );
        let mut tui = crate::tui::test_support::make_test_tui()?;
        while events.try_recv().is_ok() {}
        let mut requests = Vec::new();
        {
            let mut adopt = Box::pin(app.adopt_fresh_session(
                &mut tui,
                &mut server,
                prepared,
                ThreadAttachPresentation::Fresh,
                /*initial_user_message*/ None,
                /*new_thread_name*/ None,
            ));
            loop {
                tokio::select! {
                    _ = &mut adopt => break,
                    command = commands.recv() => {
                        let command = command.expect("account request");
                        let CloudOperation::Request(request) = command.operation else {
                            panic!("expected account/read");
                        };
                        requests.push(request.method_name().to_owned());
                        let response = match *request {
                            ClientRequest::GetAccount { .. } => Ok(serde_json::json!({
                                "account": {
                                    "type": "chatgpt",
                                    "email": "user@example.com",
                                    "planType": "pro",
                                    "workspaceName": "Cloud workspace"
                                },
                                "requiresOpenaiAuth": true
                            })),
                            _ => Err(JSONRPCErrorError {
                                code: -32601,
                                message: format!("{} is not supported by the cloud backend yet.", request.method_name()),
                                data: None,
                            }),
                        };
                        command.response.send(Ok(response)).unwrap();
                    }
                }
            }
        }
        assert_eq!(requests, ["account/read"]);
        assert_eq!(app.active_thread_id(), Some(id));
        assert_eq!(
            (
                app.chat_widget.has_chatgpt_account(),
                app.chat_widget.has_codex_backend_auth(),
                app.chat_widget.requires_openai_auth,
                app.chat_widget.current_plan_type(),
            ),
            (
                true,
                true,
                true,
                Some(codex_protocol::account::PlanType::Pro)
            )
        );
        let history = std::iter::from_fn(|| events.try_recv().ok())
            .filter_map(|event| match event {
                AppEvent::InsertHistoryCell(cell) => {
                    Some(lines_to_single_string(&cell.display_lines(/*width*/ 1000)))
                }
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        insta::allow_duplicates! {
            insta::assert_snapshot!(normalize_snapshot_paths(history).trim(), @"
            >_ OpenAI Codex (v0.0.0)
                 /tmp/project
            ");
        }
    }
    Ok(())
}

#[tokio::test]
async fn new_session_on_same_provider_preserves_quota_and_pending_recovery() -> Result<()> {
    let (mut app, mut events, _ops) = make_test_app_with_channels().await;
    app.config.cli_auth_credentials_store_mode = codex_login::AuthCredentialsStoreMode::File;
    app_test_support::write_chatgpt_auth(
        app.config.codex_home.as_path(),
        app_test_support::ChatGptAuthFixture::new("test-token").plan_type("pro"),
        codex_login::AuthCredentialsStoreMode::File,
    )
    .expect("write synthetic auth");
    let backend = wiremock::MockServer::start().await;
    std::fs::write(
        app.config.codex_home.join("config.toml"),
        format!(
            "cli_auth_credentials_store = 'file'\nchatgpt_base_url = {:?}\n",
            backend.uri()
        ),
    )?;
    let (mut server, _requests, proxy) =
        Box::pin(session_lifecycle_requests::start_recording_remote_app_server(&app.config))
            .await?;
    let client_home = tempdir()?;
    std::fs::write(
        client_home.path().join("config.toml"),
        "model_provider = 'amazon-bedrock'\n",
    )?;
    app.local_settings.codex_home = client_home.path().abs();
    app.app_server_target = AppServerTarget::Remote {
        endpoint: crate::resolve_remote_addr("ws://127.0.0.1:4500")?,
    };
    let mut tui = crate::tui::test_support::make_test_tui()?;
    *app.model_catalog.provider_write.lock().await =
        crate::model_catalog::ProviderChange::Unconfirmed;
    Box::pin(app.start_fresh_session(
        &mut tui,
        &mut server,
        FreshSessionStart::PreserveCurrentView(None),
        /*initial_user_message*/ None,
        /*new_thread_name*/ None,
    ))
    .await;
    app.drain_active_thread_events(&mut tui).await?;
    assert!(app.chat_widget.has_chatgpt_account());
    let mut snapshot = super::rate_limits::rate_limit_snapshot(
        /*used_percent*/ 41, /*rate_limit_reached_type*/ None,
        /*spend_control_reached*/ None,
    );
    app.chat_widget
        .on_rate_limit_snapshot(Some(snapshot.clone()));
    app.chat_widget.hold_rate_limit_recovery();
    let (request_id, hard_stop_generation) = app
        .rate_limit_refresh_state
        .start(
            RateLimitRefreshOrigin::Recovery,
            &mut app.rate_limit_hard_stop_generation,
        )
        .expect("start quota recovery");

    for from_task_list in [false, true] {
        let previous = app.active_thread_id().expect("active thread");
        if from_task_list {
            Box::pin(app.archive_current_thread(&mut tui, &mut server)).await?;
            assert!(app.active_thread_id().is_none());
            assert_eq!(app.chat_widget.config_ref().model_provider_id, "openai");
        }
        Box::pin(app.start_fresh_session(
            &mut tui,
            &mut server,
            FreshSessionStart::PreserveCurrentView(None),
            /*initial_user_message*/ None,
            /*new_thread_name*/ None,
        ))
        .await;
        app.drain_active_thread_events(&mut tui).await?;
        assert_ne!(
            app.active_thread_id().expect("/new opened a thread"),
            previous
        );
        assert_eq!(app.chat_widget.config_ref().model_provider_id, "openai");
        let state = serde_json::to_value(app.chat_widget.statusline_state())?;
        assert_eq!(
            state["account"]["rate_limits"][0]["primary_limit"]["used_percent"],
            41.0
        );
    }
    app.chat_widget.apply_external_edit("after recovery".into());
    app.chat_widget
        .handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(
        app.chat_widget.queued_user_message_texts(),
        ["after recovery"]
    );
    snapshot.primary.as_mut().unwrap().used_percent = 60;
    let reply = AppEvent::RateLimitsLoaded {
        request_id,
        origin: RateLimitRefreshOrigin::Recovery,
        hard_stop_generation,
        source: RateLimitSource::Account,
        result: Ok(super::rate_limits::account_rate_limits_response(snapshot)),
    };
    Box::pin(app.handle_event(&mut tui, &mut server, reply)).await?;
    assert!(std::iter::from_fn(|| events.try_recv().ok()).any(|event| {
        matches!(event, AppEvent::CodexOp(Op::UserTurn { items, .. })
            if matches!(items.as_slice(), [UserInput::Text { text, .. }] if text == "after recovery"))
    }));
    let state = serde_json::to_value(app.chat_widget.statusline_state())?;
    assert_eq!(
        state["account"]["rate_limits"][0]["primary_limit"]["used_percent"],
        60.0
    );
    server.shutdown().await?;
    proxy.await??;
    Ok(())
}

#[tokio::test]
async fn switching_to_a_cached_side_chat_clears_the_previous_providers_quota() -> Result<()> {
    let mut app = make_test_app().await;
    let mut server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let started = server.start_thread(&app.config).await?;
    let parent = started.session.thread_id;
    app.enqueue_primary_thread_session(started.session, started.turns)
        .await?;
    app.drain_active_thread_events(&mut tui).await?;
    set_chatgpt_auth(&mut app.chat_widget);
    assert_eq!(app.rate_limit_source(), Some(RateLimitSource::Account));
    let quota = super::rate_limits::rate_limit_snapshot(
        /*used_percent*/ 73, /*rate_limit_reached_type*/ None,
        /*spend_control_reached*/ None,
    );
    app.chat_widget.on_rate_limit_snapshot(Some(quota.clone()));
    let state = serde_json::to_value(app.chat_widget.statusline_state())?;
    assert_eq!(
        state["account"]["rate_limits"][0]["primary_limit"]["used_percent"],
        73.0
    );
    let (request_id, hard_stop_generation) = app
        .rate_limit_refresh_state
        .start(
            RateLimitRefreshOrigin::Periodic,
            &mut app.rate_limit_hard_stop_generation,
        )
        .expect("start quota refresh");

    let child = ThreadId::new();
    let mut session = test_thread_session(child, app.config.cwd.to_path_buf());
    session.model_provider_id = "amazon-bedrock".into();
    app.threads
        .side_threads
        .insert(child, SideThreadState::new(parent));
    app.ensure_thread_channel(child)
        .store
        .lock()
        .await
        .set_session(session, Vec::new());
    app.select_agent_thread(&mut tui, &mut server, child)
        .await?;

    Box::pin(app.handle_event(
        &mut tui,
        &mut server,
        AppEvent::RateLimitsLoaded {
            request_id,
            hard_stop_generation,
            source: RateLimitSource::Account,
            origin: RateLimitRefreshOrigin::Periodic,
            result: Ok(super::rate_limits::account_rate_limits_response(quota)),
        },
    ))
    .await?;
    let state = serde_json::to_value(app.chat_widget.statusline_state())?;
    assert_eq!(state["thread"]["model"]["provider"], "amazon-bedrock");
    assert_eq!(state["account"]["rate_limits"], serde_json::json!([]));
    assert_eq!(app.rate_limit_source(), None);
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn thread_account_uses_only_a_matching_server_default() -> Result<()> {
    let (client, mut commands, _events) =
        codex_app_server_client::CloudClient::channel(/*capacity*/ 1);
    let mut server = AppServerSession::new(
        crate::backend_id::BackendId::new(),
        codex_app_server_client::AppServerClient::Cloud(client),
        crate::app_server_session::ThreadParamsMode::Remote,
    );
    for (provider, default_at_config_read) in [
        ("openai", "openai"),
        ("amazon-bedrock", "openai"),
        // The server switched to Bedrock after account/read returned ChatGPT.
        ("amazon-bedrock", "amazon-bedrock"),
    ] {
        let id = ThreadId::new();
        let mut session = test_thread_session(id, test_path_buf("/project"));
        session.model_provider_id = provider.to_string();
        let (account, ()) = tokio::join!(server.read_thread_account(&session), async {
            use codex_app_server_client::CloudOperation::Request;
            let command = commands.recv().await.unwrap();
            assert!(matches!(command.operation, Request(req) if matches!(
                req.as_ref(),
                ClientRequest::GetAccount { .. }
            )));
            command
                .response
                .send(Ok(Ok(serde_json::json!({
                    "account": {"type": "chatgpt", "email": "user@example.com", "planType": "pro"},
                    "requiresOpenaiAuth": true
                }))))
                .unwrap();
            let command = commands.recv().await.unwrap();
            assert!(matches!(command.operation, Request(req) if matches!(
                req.as_ref(),
                ClientRequest::ConfigRead { params, .. } if params.cwd.is_none()
            )));
            command
                .response
                .send(Ok(Ok(serde_json::json!({
                    "config": { "model_provider": default_at_config_read },
                    "origins": {}
                }))))
                .unwrap();
        });
        if provider == "openai" {
            assert!(account?.has_chatgpt_account());
        } else {
            assert!(account.is_err());
        }
    }
    Ok(())
}

#[tokio::test]
async fn new_sessions_preserve_yolo_launch_and_later_permission_choices() -> Result<()> {
    let (mut app, _events, _ops) = make_test_app_with_channels().await;
    app.harness_overrides.approval_policy = Some(AskForApproval::Never.to_core());
    app.harness_overrides.sandbox_mode =
        Some(codex_protocol::config_types::SandboxMode::DangerFullAccess);
    let (mut server, requests, proxy) = start_recording_app_server(
        &app.config,
        /*blocked_thread_list*/ None,
        /*failed_thread_name*/ None,
    )
    .await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let mut loaded_config = app.config.clone();
    loaded_config
        .permissions
        .approval_policy
        .set(AskForApproval::OnRequest.to_core())?;
    loaded_config
        .permissions
        .set_permission_profile(PermissionProfile::read_only())?;
    let loaded = server.start_thread(&loaded_config).await?;
    app.select_agents_overview_thread(&mut tui, &mut server, loaded.session.thread_id)
        .await?;
    for picker_change in [false, true] {
        if picker_change {
            // Start the next chat before the picker notification reaches the widget.
            app.select_permission_profile(
                &mut server,
                PermissionProfileSelection {
                    profile_id: ":read-only".into(),
                    approval_policy: Some(AskForApproval::OnRequest),
                    approvals_reviewer: Some(ApprovalsReviewer::User),
                    display_label: "Read only".into(),
                },
            )
            .await;
        }
        app.start_fresh_session(
            &mut tui,
            &mut server,
            FreshSessionStart::PreserveCurrentView(None),
            /*initial_user_message*/ None,
            /*new_thread_name*/ None,
        )
        .await;
        let id = app.chat_widget.thread_id().expect("new thread");
        let action = if picker_change {
            AppCommand::review(codex_app_server_protocol::ReviewTarget::UncommittedChanges)
        } else {
            app.chat_widget
                .submit_user_message_as_plain_user_turn("hello".into())
                .expect("first turn")
        };
        app.submit_thread_op(&mut server, id, action).await?;
    }
    let turns = recorded_params(&requests, "turn/start");
    assert_eq!(turns.len(), 1);
    for field in [
        "approvalPolicy",
        "approvalsReviewer",
        "permissions",
        "sandboxPolicy",
    ] {
        assert!(turns[0][field].is_null(), "{field}");
    }
    assert_eq!(recorded_params(&requests, "review/start").len(), 1);
    // Only the picker edit updates settings. The first prompt and /review do not replay it.
    assert_eq!(
        recorded_params(&requests, "thread/settings/update").len(),
        1
    );
    let params = recorded_params(&requests, "thread/start");
    assert_eq!(
        params
            .iter()
            .skip(1)
            .map(|params| serde_json::json!({
                "approvalPolicy": params["approvalPolicy"],
                "sandbox": params["sandbox"],
                "permissions": params["permissions"],
            }))
            .collect::<Vec<_>>(),
        vec![
            serde_json::json!({"approvalPolicy": "never", "sandbox": "danger-full-access", "permissions": null}),
            serde_json::json!({"approvalPolicy": "on-request", "sandbox": null, "permissions": ":read-only"}),
        ]
    );
    server.shutdown().await?;
    proxy.await??;
    Ok(())
}

#[tokio::test]
async fn new_session_preserves_vim_line_yank() -> Result<()> {
    let (mut app, _events, _ops) = make_test_app_with_channels().await;
    let home = tempdir()?;
    app.config.codex_home = home.path().to_path_buf().abs();
    app.config.sqlite = SqliteConfig::new_for_testing(home.path().abs());
    app.chat_widget.toggle_vim_mode_and_notify();
    app.chat_widget.insert_str("saved line");
    for code in [KeyCode::Esc, KeyCode::Char('d'), KeyCode::Char('d')] {
        app.chat_widget
            .handle_key_event(KeyEvent::new(code, KeyModifiers::NONE));
    }
    assert_eq!(app.chat_widget.composer_text_with_pending(), "");

    let (mut server, _requests, proxy) = start_recording_app_server_with_history(
        &app.config,
        HistoryCapabilities::Current,
        /*blocked_thread_list*/ None,
        /*failed_thread_name*/ None,
        crate::app_server_session::ThreadParamsMode::Embedded,
        LoaderOverrides::default(),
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

    app.chat_widget.toggle_vim_mode_and_notify();
    app.chat_widget.insert_str("new line");
    app.chat_widget
        .handle_key_event(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::NONE));
    assert_eq!(
        app.chat_widget.composer_text_with_pending(),
        "new line\nsaved line"
    );
    let composer_lines = render_bottom_popup(&app.chat_widget, /*width*/ 80)
        .lines()
        .take(2)
        .collect::<Vec<_>>()
        .join("\n");
    insta::assert_snapshot!(composer_lines);
    server.shutdown().await?;
    proxy.await??;
    Ok(())
}

#[tokio::test]
async fn widget_replacement_preserves_mention_usage_with_history_disabled() -> Result<()> {
    let (mut app, _events, _ops) = make_test_app_with_channels().await;
    app.local_settings.history.persistence = HistoryPersistence::None;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let skills = SkillsListResponse {
        data: vec![SkillsListEntry {
            cwd: app.config.cwd.to_path_buf(),
            skills: ["statsig", "status"]
                .into_iter()
                .map(|name| SkillMetadata {
                    name: name.to_owned(),
                    description: String::new(),
                    short_description: None,
                    interface: None,
                    dependencies: None,
                    path: app
                        .config
                        .cwd
                        .to_path_buf()
                        .join(name)
                        .join("SKILL.md")
                        .abs()
                        .into(),
                    scope: SkillScope::User,
                    enabled: true,
                    plugin_id: None,
                })
                .collect(),
            errors: Vec::new(),
        }],
    };
    let init = app.chatwidget_init_for_forked_or_resumed_thread(
        &mut tui,
        app.config.clone(),
        /*initial_user_message*/ None,
    );
    app.replace_chat_widget(ChatWidget::new_with_app_event(init));
    app.chat_widget.set_skills_from_response(skills.clone());
    app.chat_widget.insert_str("$status");
    app.chat_widget.handle_key_event(KeyCode::Enter.into());

    let init = app.chatwidget_init_for_forked_or_resumed_thread(
        &mut tui,
        app.config.clone(),
        /*initial_user_message*/ None,
    );
    app.replace_chat_widget(ChatWidget::new_with_app_event(init));
    app.chat_widget.set_skills_from_response(skills);
    app.chat_widget.insert_str("$stat");
    insta::assert_snapshot!(normalize_snapshot_paths(render_bottom_popup(
        &app.chat_widget,
        /*width*/ 80
    )));
    assert!(
        !app.local_settings
            .codex_home
            .join("mention_usage.json")
            .exists()
    );
    Ok(())
}

#[tokio::test]
async fn replacement_uses_server_defaults_and_preserves_explicit_launch_settings() -> Result<()> {
    for (managed_effort, explicit, expected_model, expected_effort) in [
        (None, "shadowed", "server-model", "high"),
        (None, "shadowed_overview", "server-model", "high"),
        (None, "network_only", "server-model", "high"),
        (None, "saved", "server-model", "high"),
        (None, "other_provider", "server-model", "high"),
        (Some("medium"), "model", "cli-model", "high"),
        (Some("medium"), "effort", "server-model", "low"),
        (None, "profile_model", "profile-model", "high"),
        (None, "profile_effort", "server-model", "low"),
        (None, "profile_summary", "server-model", "high"),
        (None, "profile_summary_off", "server-model", "high"),
        (None, "profile_summary_cli", "server-model", "high"),
        (Some("medium"), "profile_model", "profile-model", "high"),
        (Some("medium"), "profile_effort", "server-model", "low"),
        (Some(""), "profile", "profile-model", "low"),
        (Some("medium"), "profile", "profile-model", "low"),
        (
            Some("medium"),
            "profile_unrelated",
            "managed-model",
            "medium",
        ),
    ] {
        let (mut app, mut events, _ops) = make_test_app_with_channels().await;
        let server_home = tempdir()?;
        let client_home = tempdir()?;
        let reviewer_settings = if explicit == "shadowed_overview" {
            "sandbox_mode = 'read-only'\napprovals_reviewer = 'user'"
        } else if explicit == "other_provider" {
            "model_provider = 'ollama'"
        } else {
            "approvals_reviewer = 'user'"
        };
        std::fs::write(
            server_home.path().join("work.config.toml"),
            format!(
                "{reviewer_settings}\nmodel = \"server-model\"\nmodel_reasoning_effort = \"high\"\ndeveloper_instructions = 'server instructions'\n"
            ),
        )?;
        std::fs::write(
            client_home.path().join("config.toml"),
            "default_permissions = ':workspace'\nmodel = \"stale-client-model\"\nmodel_reasoning_effort = \"low\"\nmodel_reasoning_summary = \"detailed\"\nfeatures.concurrent_reasoning_summaries = true\nfeatures.terminal_visualization_instructions = true\ndeveloper_instructions = 'client instructions'\n",
        )?;
        if let Some(effort) = managed_effort {
            let effort = if effort.is_empty() {
                String::new()
            } else {
                format!("model_reasoning_effort = {effort:?}\n")
            };
            std::fs::write(
                server_home.path().join("requirements.toml"),
                format!("[models.new_thread]\nmodel = \"managed-model\"\n{effort}"),
            )?;
        }
        let mut server_config = app.config.clone();
        server_config.codex_home = server_home.path().to_path_buf().abs();
        server_config.sqlite = SqliteConfig::new_for_testing(server_home.path().abs());
        if explicit.starts_with("shadowed") {
            let path = client_home.path().join("managed.toml");
            std::fs::write(&path, "model_reasoning_effort = 'medium'")?;
            app.loader_overrides.managed_config_path = Some(path);
        }
        let overview = explicit.starts_with("profile_summary") || explicit == "shadowed_overview";
        let (mut server, requests, proxy) = start_recording_app_server_with_history(
            &server_config,
            HistoryCapabilities::Current,
            /*blocked_thread_list*/ None,
            /*failed_thread_name*/ None,
            if overview {
                crate::app_server_session::ThreadParamsMode::Embedded
            } else {
                crate::app_server_session::ThreadParamsMode::Remote
            },
            LoaderOverrides {
                user_config_path: Some(server_home.path().join("work.config.toml").abs()),
                user_config_profile: Some("work".parse()?),
                system_requirements_path: Some(server_home.path().join("requirements.toml")),
                ..LoaderOverrides::without_managed_config_for_tests()
            },
        )
        .await?;
        server = server.with_remote_cwd_override(Some(server_config.cwd.to_path_buf()));
        server.bootstrap(&server_config).await?;
        app.config.codex_home = client_home.path().to_path_buf().abs();
        app.config.sqlite = SqliteConfig::new_for_testing(client_home.path().abs());
        app.configure_test_session_quiet(ThreadSessionState {
            model_provider_id: server_config.model_provider_id.clone(),
            ..test_thread_session(ThreadId::new(), client_home.path().to_path_buf())
        });
        match explicit {
            "network_only" => app
                .cli_kv_overrides
                .push(("network.enabled".into(), false.into())),
            "model" => app.harness_overrides.model = Some("cli-model".to_string()),
            "effort" | "shadowed" | "shadowed_overview" => app.cli_kv_overrides.push((
                "model_reasoning_effort".to_string(),
                TomlValue::String("low".to_string()),
            )),
            profile @ ("profile"
            | "profile_model"
            | "profile_effort"
            | "profile_unrelated"
            | "profile_summary"
            | "profile_summary_off"
            | "profile_summary_cli") => {
                let path = client_home.path().join("work.config.toml");
                std::fs::write(
                    &path,
                    match profile {
                        "profile_model" => "model = \"profile-model\"\n",
                        "profile_effort" => "model_reasoning_effort = \"low\"\n",
                        "profile_unrelated" => "model_verbosity = \"low\"\n",
                        "profile_summary" => {
                            "model_reasoning_summary = \"detailed\"\nfeatures.concurrent_reasoning_summaries = true\n"
                        }
                        "profile_summary_off" | "profile_summary_cli" => {
                            "model_reasoning_summary = \"detailed\"\nfeatures.concurrent_reasoning_summaries = false\n"
                        }
                        _ => "model = \"profile-model\"\nmodel_reasoning_effort = \"low\"\n",
                    },
                )?;
                app.loader_overrides.user_config_path = Some(path.abs());
                app.loader_overrides.user_config_profile = Some("work".parse()?);
            }
            _ => {}
        }
        if explicit == "profile_summary_cli" {
            app.cli_kv_overrides.push((
                "features.concurrent_reasoning_summaries".into(),
                true.into(),
            ));
        }
        if overview {
            app.app_server_target = AppServerTarget::LocalDaemon {
                allow_embedded_fallback: true,
                endpoint: crate::RemoteAppServerEndpoint::UnixSocket {
                    socket_path: client_home.path().join("daemon.sock").abs(),
                },
            };
            app.backend_registry.connect(&server);
            app.open_agents_overview(&server);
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
        let starts = recorded_params(&requests, "thread/start");
        assert_eq!(starts.len(), 1);
        assert_eq!(
            (
                starts[0]["config"].get("model_reasoning_summary"),
                starts[0]["config"]["features"].get("concurrent_reasoning_summaries"),
            ),
            (
                explicit
                    .starts_with("profile_summary")
                    .then_some(&serde_json::json!("detailed")),
                explicit
                    .starts_with("profile_summary")
                    .then_some(&serde_json::json!(explicit != "profile_summary_off")),
            ),
            "{explicit}",
        );
        assert_eq!(
            (
                &starts[0]["model"],
                &starts[0]["config"]["model_reasoning_effort"]
            ),
            (
                &serde_json::json!((expected_model != "server-model").then_some(expected_model)),
                &serde_json::json!((expected_effort != "high").then_some(expected_effort))
            ),
        );
        assert_eq!(
            recorded_params(&requests, "config/read")
                .into_iter()
                .filter(|params| params["includeLayers"] == true)
                .collect::<Vec<_>>(),
            vec![serde_json::json!({"cwd": if overview {
                    client_home.path().display().to_string()
                } else {
                    server_config.cwd.display().to_string()
                }, "includeLayers": true, "excludeOrigins": null})],
        );
        if explicit.starts_with("shadowed") {
            assert!(starts[0]["config"].get("model_reasoning_effort").is_none());
        }
        assert!(starts[0]["approvalsReviewer"].is_null(), "{explicit}");
        assert!(starts[0]["permissions"].is_null(), "{explicit}");
        assert!(starts[0]["sandbox"].is_null(), "{explicit}");
        if explicit == "network_only" {
            assert_eq!(starts[0]["config"]["network"]["enabled"], false);
        }
        if explicit == "shadowed_overview" {
            assert_eq!(
                app.chat_widget
                    .config_ref()
                    .permissions
                    .permission_profile(),
                &PermissionProfile::read_only()
            );
        }
        assert!(starts[0]["approvalPolicy"].is_null(), "{explicit}");
        if explicit == "other_provider" {
            let session = app.root_session().await.expect("started thread");
            assert_eq!(
                (
                    session.model_provider_id.as_str(),
                    session.approvals_reviewer
                ),
                ("ollama", ApprovalsReviewer::User)
            );
        }
        assert_eq!(
            app.chat_widget.config_ref().approvals_reviewer,
            ApprovalsReviewer::User,
            "{explicit}"
        );
        if explicit == "saved" {
            assert_eq!(
                starts[0]["developerInstructions"],
                format!(
                    "server instructions\n\n{}",
                    crate::terminal_visualization_instructions::TERMINAL_VISUALIZATION_INSTRUCTIONS
                )
            );
            let rendered = render_bottom_popup(&app.chat_widget, /*width*/ 140)
                .replace(&server_config.cwd.display().to_string(), "<PROJECT>");
            insta::assert_snapshot!(rendered, @"
            › Ask Codex to do anything

              server-model high · <PROJECT>
              ← for agents · ? for shortcuts
            ");
        }
        if overview {
            // Opening the overview starts background RPCs. Let them finish before
            // closing the client so the proxy is not writing to a closed socket.
            loop {
                let event = events.recv().await.expect("agents overview refresh");
                if matches!(event, AppEvent::AgentsOverviewThreadsLoaded { .. }) {
                    break;
                }
            }
        }
        let Some(Op::UserTurn {
            model,
            effort,
            summary,
            ..
        }) = app
            .chat_widget
            .submit_user_message_as_plain_user_turn("hello".into())
        else {
            panic!("expected a first turn for {explicit}");
        };
        assert_eq!(
            (
                model.as_str(),
                effort.map(|e| e.to_string()),
                serde_json::json!(summary)
            ),
            (
                expected_model,
                Some(expected_effort.to_owned()),
                if explicit == "other_provider" {
                    serde_json::Value::Null
                } else if explicit.starts_with("profile_summary") {
                    serde_json::json!("detailed")
                } else {
                    serde_json::json!("auto")
                }
            ),
            "{explicit}"
        );
        server.shutdown().await?;
        proxy.await??;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_implementation_reads_approved_plan_file_in_fresh_session() -> Result<()> {
    let (mut app, mut events, _ops) = make_test_app_with_channels().await;
    // Match the canonical CODEX_HOME used at launch.
    app.config.codex_home = app.config.codex_home.canonicalize()?;
    let model = responses::start_mock_server().await;
    app_test_support::MockResponsesConfig::new(&model.uri())
        // Exercise the local executor's file read without requiring a platform sandbox helper.
        .with_sandbox_mode("danger-full-access")
        .with_root_config("instructions = 'Help the user.'")
        .write(app.config.codex_home.as_path())?;
    let workspace = tempdir()?;
    app.config = app
        .rebuild_config_for_cwd(workspace.path().canonicalize()?)
        .await?;
    let mut server = crate::start_embedded_app_server_for_picker(&app.config).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let plan = format!(
        "# Plan\n{}\n- Verify the final step.\n",
        "- Update the parser.\n".repeat(3_000)
    );
    let source = server.start_thread(&app.config).await?;
    let source_id = source.session.thread_id;
    app.enqueue_primary_thread_session(source.session, source.turns)
        .await?;
    Box::pin(app.handle_event(
        &mut tui,
        &mut server,
        AppEvent::ImplementPlanInFreshSession { plan: plan.clone() },
    ))
    .await?;
    let thread_id = app.chat_widget.thread_id().expect("fresh thread");
    assert_ne!(thread_id, source_id);
    let attachments = app.config.codex_home.join("attachments");
    let mut dirs = std::fs::read_dir(&attachments)?;
    let path = dirs
        .next()
        .expect("attachment directory")?
        .path()
        .join("approved-plan.md");
    assert!(dirs.next().is_none());
    assert_eq!(std::fs::read(&path)?, plan.as_bytes());
    let path = path.to_str().expect("UTF-8 attachment path");
    let command = if cfg!(windows) {
        format!(
            "Get-Content -LiteralPath '{}' -Tail 1",
            path.replace("'", "''")
        )
    } else {
        format!("tail -n 1 {}", shlex::try_quote(path)?)
    };
    let read_args = serde_json::json!({ "cmd": command });
    let response = responses::mount_sse_sequence(
        &model,
        vec![
            responses::sse(vec![
                responses::ev_response_created("read"),
                responses::ev_function_call("read_plan", "exec_command", &read_args.to_string()),
                responses::ev_completed("read"),
            ]),
            responses::sse_completed("implemented"),
        ],
    )
    .await;

    let mut user_rows = Vec::new();
    while let Ok(event) = events.try_recv() {
        match event {
            AppEvent::InsertHistoryCell(cell) if cell.as_any().is::<UserHistoryCell>() => {
                user_rows
                    .push(lines_to_single_string(&cell.raw_lines()).replace(path, "<PLAN_FILE>"));
            }
            event @ (AppEvent::SubmitThreadOp { .. } | AppEvent::CodexOp(_)) => {
                Box::pin(app.handle_event(&mut tui, &mut server, event)).await?;
            }
            _ => {}
        }
    }
    insta::assert_snapshot!(user_rows.join("\n"), @"Read the approved plan at <PLAN_FILE> and implement it.");
    super::safety_buffering::wait_for_turn_completed(&mut app, &mut server, thread_id).await;
    let requests = response.requests();
    let [initial, after_read] = requests.as_slice() else {
        panic!("expected a plan read and a follow-up request")
    };
    let output = after_read
        .function_call_output_text("read_plan")
        .expect("plan read result");
    assert!(output.contains("- Verify the final step."), "{output}");
    let mut body = initial.body_json();
    let prompt = body["input"].as_array_mut().unwrap().last_mut().unwrap();
    assert_eq!(prompt["role"], "user");
    let text = &mut prompt["content"][0]["text"];
    *text = text.as_str().unwrap().replace(path, "<PLAN_FILE>").into();
    insta::assert_snapshot!(
        "clear_context_plan_request",
        context_snapshot::format_context_snapshot(
            "Clear context and implement the approved plan in a fresh thread.",
            &[context_snapshot::SnapshotEntry::body(&body)],
            &ContextSnapshotOptions::default().rewrite_known_segments(),
        )
    );
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn plan_implementation_handles_unavailable_attachment() -> Result<()> {
    for (write_fails, oversized) in [(true, false), (false, false), (false, true)] {
        crate::boxed_future!(assert_plan_implementation_with_unavailable_attachment(
            write_fails,
            oversized,
        ))
        .await?;
    }
    Ok(())
}

#[tokio::test]
async fn plan_implementation_cancels_only_its_cloud_inventory_refresh() -> Result<()> {
    for (owned, queued) in [(true, false), (false, false), (false, true)] {
        let (mut app, _events, _ops) = make_test_app_with_channels().await;
        let (client, mut commands, _server_events) =
            codex_app_server_client::CloudClient::channel(/*capacity*/ 1);
        let backend_id = crate::backend_id::BackendId::new();
        let mut server = AppServerSession::new(
            backend_id,
            codex_app_server_client::AppServerClient::Cloud(client),
            crate::app_server_session::ThreadParamsMode::Embedded,
        );
        let refresh_owner = if owned {
            backend_id
        } else {
            crate::backend_id::BackendId::new()
        };
        app.backend_registry.connect(&server);
        if queued {
            app.agents_overview
                .pending_refresh_backends
                .push_back(backend_id);
        }
        let request_id = uuid::Uuid::new_v4();
        app.agents_overview.active_refresh = Some((request_id, refresh_owner));
        let (guard, mut dropped) = tokio::sync::oneshot::channel::<()>();
        app.agents_overview.refresh_task = Some(tokio::spawn(async move {
            let _guard = guard;
            std::future::pending::<()>().await;
        }));
        let mut tui = crate::tui::test_support::make_test_tui()?;
        let (result, ()) = tokio::join!(
            app.implement_plan_in_fresh_session(&mut tui, &mut server, "# Plan".into()),
            async {
                let request = commands.recv().await.expect("fresh session config request");
                assert!(matches!(
                    request.operation,
                    codex_app_server_client::CloudOperation::Request(request)
                        if matches!(*request, codex_app_server_protocol::ClientRequest::ConfigRead { .. })
                ));
                if owned {
                    assert!(matches!(
                        dropped.try_recv(),
                        Err(tokio::sync::oneshot::error::TryRecvError::Closed)
                    ));
                } else {
                    assert!(matches!(
                        dropped.try_recv(),
                        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
                    ));
                }
                request
                    .response
                    .send(Err(std::io::Error::other("config unavailable")))
                    .unwrap();
            }
        );
        result?;
        assert_eq!(
            app.agents_overview.active_refresh,
            (!owned).then_some((request_id, refresh_owner))
        );
        assert!(app.agents_overview.pending_refresh_backends.is_empty());
        if let Some(task) = app.agents_overview.refresh_task.take() {
            task.abort();
        }
    }
    Ok(())
}

async fn assert_plan_implementation_with_unavailable_attachment(
    write_fails: bool,
    oversized: bool,
) -> Result<()> {
    let (mut app, mut events, _ops) = make_test_app_with_channels().await;
    let model = responses::start_mock_server().await;
    let response = responses::mount_sse_once(&model, responses::sse_completed("implemented")).await;
    let attachments = app.config.codex_home.join("attachments");
    let config = app_test_support::MockResponsesConfig::new(&model.uri());
    let config = if write_fails {
        std::fs::write(&attachments, "")?;
        config.with_sandbox_mode("danger-full-access")
    } else {
        let denied_path = serde_json::to_string(attachments.as_path())?;
        config
            // The embedded test executor has no sandbox helper for AGENTS.md discovery.
            .with_root_config("default_permissions = 'no-attachments'\nproject_doc_max_bytes = 0")
            .with_extra_config(&format!(
                "[permissions.no-attachments.filesystem]\n\":root\" = 'read'\n{denied_path} = 'deny'"
            ))
    };
    config.write(app.config.codex_home.as_path())?;
    let workspace = tempdir()?;
    app.config = app
        .rebuild_config_for_cwd(workspace.path().canonicalize()?)
        .await?;
    let mut server = crate::start_embedded_app_server_for_picker(&app.config).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let source = server.start_thread(&app.config).await?;
    let source_id = source.session.thread_id;
    app.enqueue_primary_thread_session(source.session, source.turns)
        .await?;
    let steps = if oversized { 3_000 } else { 1_000 };
    let plan = format!(
        "# Plan\n{}- Verify the final step.",
        "- Update the parser.\n".repeat(steps)
    );
    crate::boxed_future!(app.handle_event(
        &mut tui,
        &mut server,
        AppEvent::ImplementPlanInFreshSession { plan: plan.clone() },
    ))
    .await?;

    if !write_fails {
        let path = std::fs::read_dir(&attachments)?
            .next()
            .expect("the app server saved the plan")?
            .path()
            .join("approved-plan.md");
        assert_eq!(std::fs::read_to_string(path)?, plan);
    }
    let thread_id = app.chat_widget.thread_id().expect("current thread");
    if oversized {
        assert_eq!(thread_id, source_id);
        assert!(response.requests().is_empty());
    } else {
        assert_ne!(thread_id, source_id);
        while let Ok(event) = events.try_recv() {
            if matches!(
                event,
                AppEvent::SubmitThreadOp { .. } | AppEvent::CodexOp(_)
            ) {
                crate::boxed_future!(app.handle_event(&mut tui, &mut server, event)).await?;
            }
        }
        super::safety_buffering::wait_for_turn_completed(&mut app, &mut server, thread_id).await;
        let request = response.single_request();
        let messages = request.inputs_of_type("message");
        let user = messages.last().expect("implementation prompt");
        assert_eq!(user["role"], "user");
        assert_eq!(user["content"][0]["text"], "Implement the plan.");
        let recovered = request
            .inputs_of_type("function_call_output")
            .iter()
            .filter(|item| item["name"] == "proposed_plan")
            .map(|item| item["output"].as_str().expect("plan chunk"))
            .collect::<String>();
        assert_eq!(recovered, plan);
    }
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn replacement_failure_keeps_current_task_and_restores_input() -> Result<()> {
    for fail_read in [false, true] {
        let (mut app, mut events, _ops) = make_test_app_with_channels().await;
        let home = tempdir()?;
        app.config.codex_home = home.path().to_path_buf().abs();
        app.config.sqlite = SqliteConfig::new_for_testing(home.path().abs());
        let current = ThreadId::new();
        app.enqueue_primary_thread_session(
            test_thread_session(current, app.config.cwd.to_path_buf()),
            Vec::new(),
        )
        .await?;
        while events.try_recv().is_ok() {}
        let original_config = app.config.clone();
        let (mut server, requests, proxy) = start_recording_app_server_with_history(
            &app.config,
            HistoryCapabilities::ThreadStartFails,
            /*blocked_thread_list*/ None,
            /*failed_thread_name*/ None,
            crate::app_server_session::ThreadParamsMode::Embedded,
            LoaderOverrides::default(),
        )
        .await?;
        if fail_read {
            std::fs::write(home.path().join("config.toml"), "invalid = [")?;
        }
        let mut tui = crate::tui::test_support::make_test_tui()?;
        app.start_fresh_session(
            &mut tui,
            &mut server,
            FreshSessionStart::PreserveCurrentView(None),
            Some("keep this request".into()),
            /*new_thread_name*/ None,
        )
        .await;
        assert_eq!(app.chat_widget.thread_id(), Some(current));
        assert_eq!(app.active_thread_id(), Some(current));
        assert!(app.active_thread_channel().is_some());
        assert_eq!(app.config, original_config);
        assert_eq!(
            app.chat_widget.composer_text_with_pending(),
            "keep this request"
        );
        assert!(recorded_params(&requests, "thread/unsubscribe").is_empty());
        assert_eq!(
            recorded_params(&requests, "thread/start").len(),
            usize::from(!fail_read)
        );
        let errors = std::iter::from_fn(|| events.try_recv().ok())
            .filter_map(|event| match event {
                AppEvent::InsertHistoryCell(cell) => {
                    Some(lines_to_single_string(&cell.display_lines(/*width*/ 1000)))
                }
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        if fail_read {
            insta::assert_snapshot!(errors, @"■ Failed to read new session defaults: config/read failed in TUI");
            server.shutdown().await?;
        } else {
            insta::assert_snapshot!(errors, @"■ Failed to start a fresh session through the app server: thread/start failed during TUI bootstrap: thread/start failed: replacement unavailable (code -32603)");

            let source = crate::start_embedded_app_server_for_picker(&app.config).await?;
            let source_id = source.backend_id();
            let destination = server.backend_id();
            app.bind_test_backend(source.backend_id());
            let mut backends = BackendSessions::from_initial(source, vec![server]);
            let destination_cwd = tempdir()?;
            std::fs::create_dir(destination_cwd.path().join(".codex"))?;
            std::fs::write(
                destination_cwd.path().join(".codex/hooks.json"),
                r#"{"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"x"}]}]}}"#,
            )?;
            // Model a destination whose trust was saved before thread/start failed.
            crate::legacy_core::config::set_project_trust_level(
                home.path(),
                destination_cwd.path(),
                codex_protocol::config_types::TrustLevel::Trusted,
            )
            .map_err(std::io::Error::other)?;
            let mut settings = app.backend_settings();
            settings.config.cwd = destination_cwd.path().to_path_buf().abs();
            let source_policy = Some(RuntimeApprovalPolicyOverride::Explicit(
                AskForApproval::Never,
            ));
            let destination_policy = Some(RuntimeApprovalPolicyOverride::Explicit(
                AskForApproval::OnRequest,
            ));
            app.runtime_approval_policy_override = source_policy;
            settings.runtime.approval_policy = destination_policy;
            backends.settings.insert(destination, settings.clone());
            backends.set_preference_key(destination, "remote.work");
            let preference_path = app.local_settings.user_config_path.clone();
            let original_preferences = std::fs::read(&preference_path).ok();
            let error = app
                .start_new_session_on_other_backend(
                    &mut tui,
                    &mut backends,
                    destination,
                    crate::app::backend_selection::NewBackendSession::CarryDraft,
                )
                .await
                .unwrap_err();
            assert!(error.contains("replacement unavailable"));
            assert_eq!(std::fs::read(&preference_path).ok(), original_preferences);
            assert_eq!(app.selected_backend_id(), source_id);
            assert_eq!(app.runtime_approval_policy_override, source_policy);
            assert_eq!(
                recorded_params(&requests, "thread/start").last().unwrap()["approvalPolicy"],
                "on-request"
            );
            assert_eq!(app.config, original_config);
            assert_eq!(app.active_thread_id(), Some(current));
            assert!(app.active_thread_channel().is_some());
            assert_eq!(app.chat_widget.thread_id(), Some(current));
            assert_eq!(
                app.chat_widget.composer_text_with_pending(),
                "keep this request"
            );
            let (retry, retry_requests, retry_proxy) = start_recording_app_server(
                &app.config,
                /*blocked_thread_list*/ None,
                /*failed_thread_name*/ None,
            )
            .await?;
            let retry_id = retry.backend_id();
            backends.insert(retry);
            backends.settings.insert(retry_id, settings);
            app.start_new_session_on_other_backend(
                &mut tui,
                &mut backends,
                retry_id,
                crate::app::backend_selection::NewBackendSession::CarryDraft,
            )
            .await
            .expect("retry switching to the trusted destination");
            assert_eq!(app.selected_backend_id(), retry_id);
            assert_eq!(
                backends.settings[&source_id].runtime.approval_policy,
                source_policy
            );
            assert_eq!(app.runtime_approval_policy_override, destination_policy);
            let starts = recorded_params(&retry_requests, "thread/start");
            assert_eq!(starts.len(), 1);
            assert_eq!(starts[0]["approvalPolicy"], "on-request");
            assert_eq!(
                recorded_params(&retry_requests, "hooks/list")[0]["cwds"],
                serde_json::json!([destination_cwd.path()])
            );
            assert!(render_bottom_popup(&app.chat_widget, /*width*/ 80).contains("SessionStart"));
            backends.shutdown().await?;
            retry_proxy.await??;
        }
        proxy.await??;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn backend_handoff_errors_are_snapshotted() -> Result<()> {
    let (mut app, mut events, _ops) = make_test_app_with_channels().await;
    let source = crate::start_embedded_app_server_for_picker(&app.config).await?;
    let (destination, requests, destination_proxy) = start_recording_app_server_with_history(
        &app.config,
        HistoryCapabilities::ConfigReadFails,
        /*blocked_thread_list*/ None,
        /*failed_thread_name*/ None,
        crate::app_server_session::ThreadParamsMode::Embedded,
        LoaderOverrides::without_managed_config_for_tests(),
    )
    .await?;
    let destination_id = destination.backend_id();
    let target = crate::resume_picker::SessionTarget {
        backend_id: destination_id,
        path: None,
        thread_id: ThreadId::new(),
        cwd: None,
        history_mode: None,
    };
    app.bind_test_backend(source.backend_id());
    let mut backends = BackendSessions::from_initial(source, vec![destination]);
    let mut tui = crate::tui::test_support::make_test_tui()?;

    app.resume_backend_session(&mut tui, &mut backends, target.clone())
        .await?;
    insta::assert_snapshot!(next_history_message(&mut events), @"■ Connection settings are unavailable. Open the session picker again.");

    backends
        .settings
        .insert(destination_id, app.backend_settings());
    app.resume_backend_session(&mut tui, &mut backends, target)
        .await?;
    let trust_error = next_history_message(&mut events);
    insta::assert_snapshot!(trust_error, @"■ Unable to check folder trust: config/read failed while checking remote project trust");

    tui.pause_events();
    // Starting a fresh thread must observe the same destination trust check as resuming one.
    app.start_new_session_on_other_backend(
        &mut tui,
        &mut backends,
        destination_id,
        crate::app::backend_selection::NewBackendSession::Fresh { name: None },
    )
    .await
    .expect("trust failure is shown in the conversation");
    assert_eq!(next_history_message(&mut events), trust_error);
    assert!(recorded_params(&requests, "thread/start").is_empty());

    backends.shutdown().await?;
    destination_proxy.await??;
    Ok(())
}

async fn mismatched_thread_server(config: &Config, id: ThreadId) -> Result<RecordingAppServer> {
    start_recording_app_server_with_history(
        config,
        HistoryCapabilities::MismatchedThreadId(id),
        /*blocked_thread_list*/ None,
        /*failed_thread_name*/ None,
        crate::app_server_session::ThreadParamsMode::Embedded,
        LoaderOverrides::without_managed_config_for_tests(),
    )
    .await
}

#[tokio::test]
async fn a_conflicting_fork_or_start_keeps_the_original_editors() -> Result<()> {
    let mut app = make_test_app().await;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let current = crate::tests::write_session_rollout(
        app.config.codex_home.as_path(),
        "2025-01-02T10-00-00",
        "2025-01-02T10:00:00Z",
        "saved session",
        &app.config.model_provider_id,
        app.config.cwd.as_path(),
    )?;
    let foreign = crate::backend_id::BackendId::new().thread(ThreadId::new());
    let (mut server, requests, proxy) =
        mismatched_thread_server(&app.config, foreign.thread_id).await?;
    let selected = server.backend_id().thread(current);
    app.bind_test_backend(selected.backend_id);
    let session = test_thread_session(current, app.config.cwd.to_path_buf());
    app.enqueue_primary_thread_session(session, Vec::new())
        .await?;
    app.chat_widget.insert_str("keep this draft");
    app.claim_thread_owner(foreign)?;
    let saved = app.chat_widget.capture_thread_input_state().unwrap();
    app.threads.input_states.insert(foreign, saved.clone());
    let original = app.chat_widget.view_id().clone();

    let fork = AppEvent::ForkCurrentSession {
        name: Some("fork".into()),
    };
    boxed_future!(app.handle_event(&mut tui, &mut server, fork)).await?;
    assert_eq!(recorded_params(&requests, "thread/fork").len(), 1);
    assert!(recorded_params(&requests, "thread/name/set").is_empty());
    assert_eq!(app.thread_views.current_key(), Some(selected));

    let started = server.start_thread(&app.config).await?;
    // A startup response can arrive after the user has already opened another task.
    app.handle_startup_thread_started(&mut server, Ok(started.clone()))
        .await?;
    app.pending_startup_thread_start = true;
    let error = app
        .handle_startup_thread_started(&mut server, Ok(started))
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains(crate::backend_id::FOREIGN_SESSION)
    );
    assert_eq!(app.thread_views.current_key(), Some(selected));
    assert_eq!(app.chat_widget.view_id(), &original);
    assert_eq!(
        app.chat_widget.composer_text_with_pending(),
        "keep this draft"
    );
    assert_eq!(app.threads.input_states.get(&foreign), Some(&saved));
    let releases = recorded_params(&requests, "thread/unsubscribe");
    assert_eq!(
        releases,
        vec![serde_json::json!({"threadId": foreign.thread_id}); 3]
    );
    server.shutdown().await?;
    proxy.await??;
    Ok(())
}

#[tokio::test]
async fn start_accepts_a_shared_id_but_resume_requires_the_requested_id() -> Result<()> {
    let (mut app, _events, _) = make_test_app_with_channels().await;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let source = crate::start_embedded_app_server_for_picker(&app.config).await?;
    let owner = source.backend_id();
    let current = ThreadId::new();
    app.bind_test_backend(owner);
    let cwd = app.config.cwd.to_path_buf();
    let session = test_thread_session(current, cwd.clone());
    app.enqueue_primary_thread_session(session, Vec::new())
        .await?;
    let draft = "private draft";
    app.chat_widget.insert_str(draft);
    let (destination, requests, proxy) = mismatched_thread_server(&app.config, current).await?;
    let backend_id = destination.backend_id();
    let mut backends = BackendSessions::from_initial(source, vec![destination]);
    backends.settings.insert(backend_id, app.backend_settings());
    let policy = RuntimeApprovalPolicyOverride::Explicit(AskForApproval::OnRequest);
    app.runtime_approval_policy_override = Some(policy);
    let slot = backends.slot(backend_id).unwrap();
    let server = backends.session_at_mut(slot);
    let started = server.start_thread(&app.config).await?;
    assert_eq!(started.session.thread_id, current);
    let loaded = server.thread_loaded_list(Default::default()).await?;
    let thread_id = ThreadId::from_string(&loaded.data[0])?;
    assert_ne!(thread_id, current);
    server.thread_inject_items(thread_id, vec![serde_json::from_str(
        r#"{"type":"message","role":"assistant","content":[{"type":"output_text","text":"history"}]}"#,
    )?]).await?;
    app.resume_backend_session(
        &mut tui,
        &mut backends,
        SessionTarget {
            backend_id,
            thread_id,
            path: None,
            cwd: None,
            history_mode: None,
        },
    )
    .await?;
    assert_eq!(recorded_params(&requests, "thread/resume").len(), 1);
    assert!(recorded_params(&requests, "turn/start").is_empty());
    assert_eq!(app.selected_backend_id(), owner);
    assert_eq!(app.active_thread_id(), Some(current));
    assert_eq!(app.runtime_approval_policy_override, Some(policy));
    assert_eq!(app.chat_widget.composer_text_with_pending(), draft);
    // A loaded thread can need a settings write to confirm --approve-for-me.
    let mut config = app.rebuild_config_for_cwd(cwd).await?;
    config.approvals_reviewer = ApprovalsReviewer::AutoReview;
    let model = app.resume_model_settings(&config);
    let mut attachment = backends.session_at_mut(slot).attachment_view(thread_id);
    let error = attachment
        .resume_thread_with_permission_overrides(
            &app.local_settings,
            config,
            thread_id,
            model,
            crate::resume_permissions::ResumePermissions::PRESET,
        )
        .await
        .unwrap_err();
    assert!(attachment.take_attachment_metadata(thread_id).subscribed);
    assert!(recorded_params(&requests, "thread/settings/update").is_empty());
    assert!(error.to_string().contains("different thread"), "{error}");
    backends.shutdown().await?;
    proxy.await??;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resumed_backend_handoff_detaches_through_the_source_connection() -> Result<()> {
    check_resumed_backend_handoff(/*running*/ false).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resumed_backend_handoff_keeps_a_running_source_subscribed() -> Result<()> {
    check_resumed_backend_handoff(/*running*/ true).await
}

async fn check_resumed_backend_handoff(running: bool) -> Result<()> {
    let (mut app, mut events, _ops) = make_test_app_with_channels().await;
    let (mut source, source_requests, source_proxy) = start_recording_app_server(
        &app.config,
        /*blocked_thread_list*/ None,
        /*failed_thread_name*/ None,
    )
    .await?;
    app.chat_widget.statusline_feature_enabled = true;
    let policy = tempdir()?;
    let requirements = policy.path().join("requirements.toml");
    std::fs::write(
        &requirements,
        "features.tui_extensions_statusline = false\n",
    )?;
    let (mut destination, destination_requests, destination_proxy) =
        start_recording_app_server_with_history(
            &app.config,
            HistoryCapabilities::Current,
            /*blocked_thread_list*/ None,
            /*failed_thread_name*/ None,
            crate::app_server_session::ThreadParamsMode::Embedded,
            LoaderOverrides {
                system_requirements_path: Some(requirements),
                ..LoaderOverrides::without_managed_config_for_tests()
            },
        )
        .await?;
    let destination_id = destination.backend_id();
    let resumed = destination.start_thread(&app.config).await?;
    let resumed_id = resumed.session.thread_id;
    let saved_item = serde_json::from_str::<codex_protocol::models::ResponseItem>(
        r#"{"type":"message","role":"assistant","content":[{"type":"output_text","text":"saved history"}]}"#,
    )?;
    destination
        .thread_inject_items(resumed.session.thread_id, vec![saved_item.clone()])
        .await?;
    let current = if running {
        let id = source.start_thread(&app.config).await?.session.thread_id;
        source.thread_inject_items(id, vec![saved_item]).await?;
        id
    } else {
        ThreadId::new()
    };
    app.ensure_thread_channel(ThreadId::new()).backend_id =
        Some(crate::backend_id::BackendId::new());
    app.enqueue_primary_thread_session(
        test_thread_session(current, app.config.cwd.to_path_buf()),
        if running {
            vec![test_turn("running", TurnStatus::InProgress, Vec::new())]
        } else {
            Vec::new()
        },
    )
    .await?;
    let task = destination
        .thread_read(resumed_id, /*include_turns*/ false)
        .await?;
    app.claim_thread_owner(destination_id.thread(resumed_id))?;
    app.threads.overview.established_tasks.insert(resumed_id);
    app.threads
        .overview
        .threads
        .insert(resumed_id, Some(task.clone()));
    let mut tui = crate::tui::test_support::make_test_tui()?;
    tui.set_owned_screen(/*owned*/ true)?;
    app.local_settings.transcript_mode = tui.transcript_mode();
    app.config.features.enable(Feature::TuiWorkspace)?;
    app.open_agents_overview(&source);
    assert!(app.workspace_center_owns_input());
    let view = app.agents_overview_view(vec![task], Some(resumed_id));
    app.agents_overview.workspace.replace_view(view);
    app.startup_protected_input_boundary = false;
    app.local_settings.tui.animations = false;
    app.local_settings.tui.close_command_center_on_chat_switch = true;
    boxed_future!(app.handle_workspace_key(&mut tui, &mut source, KeyCode::Enter.into())).await;
    let target = loop {
        match events.try_recv()? {
            event @ AppEvent::SelectAgentsOverviewThread { .. } => {
                boxed_future!(app.handle_event(&mut tui, &mut source, event)).await?;
            }
            AppEvent::ResumeBackendSession(target) => break target,
            _ => {}
        }
    };
    let frame = buffer_text(tui.terminal.previous_buffer());
    let (opening_task, _) = frame
        .lines()
        .find_map(|row| row.split_once("◌ Opening…"))
        .expect("opening task row");
    insta::assert_snapshot!(opening_task.trim(), @"› ○ Untitled task");
    let source_approval =
        exec_approval_request(current, "running", "command", /*approval_id*/ None);
    let mut resolved_approval =
        exec_approval_request(current, "running", "resolved", /*approval_id*/ None);
    if let ServerRequest::CommandExecutionRequestApproval { request_id, .. } =
        &mut resolved_approval
    {
        *request_id = AppServerRequestId::Integer(2);
    }
    if running {
        for request in [&source_approval, &resolved_approval] {
            app.handle_app_server_event(
                &source,
                codex_app_server_client::AppServerEvent::ServerRequest(Box::new(request.clone())),
            )
            .await;
        }
    } else {
        let approval = exec_approval_request(resumed_id, "turn", "call", /*approval_id*/ None);
        let buffered = crate::app::app_server_requests::BufferedServerRequest::new(
            approval,
            &destination.request_handle(),
        );
        app.threads
            .overview
            .dispatched_requests
            .insert(resumed_id, vec![buffered]);
    }
    app.bind_test_backend(source.backend_id());
    let mut backends = BackendSessions::from_initial(source, vec![destination]);
    backends
        .settings
        .insert(destination_id, app.backend_settings());
    let mut stale_input = app.chat_widget.capture_thread_input_state().unwrap();
    stale_input.provider_error = Some(
        codex_app_server_protocol::ModelProviderError::ModelProviderNotConfigured {
            model_provider: "repaired-provider".into(),
        },
    );
    app.threads
        .input_states
        .insert(destination_id.thread(resumed_id), stale_input);
    let source_id = app.selected_backend_id();
    let source_cwd = tempdir()?;
    app.runtime_working_directory_override = Some(source_cwd.path().to_path_buf());
    app.runtime_approval_policy_override = Some(RuntimeApprovalPolicyOverride::Explicit(
        AskForApproval::Never,
    ));
    app.runtime_approvals_reviewer_override = Some(ApprovalsReviewer::AutoReview);
    app.runtime_permission_profile_override =
        Some(RuntimePermissionProfileOverride::from_config(&app.config));

    app.resume_backend_session(&mut tui, &mut backends, target)
        .await?;

    assert!(!app.chat_widget.custom_statusline_enabled());
    let resumes = recorded_params(&destination_requests, "thread/resume");
    assert_eq!(resumes.len(), 1);
    assert_ne!(resumes[0]["cwd"], serde_json::json!(source_cwd.path()));
    assert!(resumes[0]["approvalPolicy"].is_null());
    assert!(resumes[0]["approvalsReviewer"].is_null());
    assert!(resumes[0]["permissions"].is_null());
    assert!(resumes[0]["sandbox"].is_null());
    assert_eq!(
        backends.settings[&source_id]
            .runtime
            .working_directory
            .as_deref(),
        Some(source_cwd.path())
    );
    assert_eq!(app.runtime_working_directory_override, None);
    assert!(app.finish_docked_task_opening(&tui, resumed_id));
    assert!(app.startup_protected_input_boundary);
    while let Some(event) = app.pop_active_thread_event() {
        app.handle_thread_event_now(event);
    }
    if !running {
        assert!(app.chat_widget.has_active_modal());
        // The modal input drain refreshes the guard before input routing resumes.
        app.chat_widget
            .protect_modal_from_held_activation_key(Instant::now());
        assert!(
            app.route_key_chord_event(&mut tui, KeyCode::Enter.into())
                .is_none()
        );
        let held =
            KeyEvent::new_with_kind(KeyCode::Enter, KeyModifiers::NONE, KeyEventKind::Repeat);
        assert!(app.route_key_chord_event(&mut tui, held).is_none());
        assert!(app.chat_widget.has_active_modal());
    }
    assert!(!app.agents_overview.workspace.is_open());
    assert_eq!(app.selected_backend_id(), destination_id);
    assert_eq!(app.chat_widget.thread_id(), Some(resumed_id));
    assert!(!app.chat_widget.has_provider_error());
    assert_eq!(
        recorded_params(&source_requests, "thread/unsubscribe"),
        if running {
            Vec::new()
        } else {
            vec![serde_json::json!({"threadId": current.to_string()})]
        }
    );
    assert_eq!(
        app.threads
            .overview
            .dispatched_requests
            .contains_key(&current),
        running
    );
    assert!(recorded_params(&destination_requests, "thread/unsubscribe").is_empty());
    if running {
        let source_slot = backends.slot(source_id).expect("source backend");
        let collision =
            exec_approval_request(resumed_id, "turn", "collision", /*approval_id*/ None);
        let session = backends.session_at(source_slot);
        let buffered = crate::app::app_server_requests::BufferedServerRequest::new(
            collision.clone(),
            &session.request_handle(),
        );
        app.handle_server_request_event(session, buffered, /*source_config*/ None)
            .await;
        assert!(
            !app.threads
                .pending_app_server_requests
                .contains_server_request(&collision)
        );
        app.handle_polled_backend_event(
            session,
            AppServerSessionEvent {
                backend_id: source_id,
                event: codex_app_server_client::AppServerEvent::ServerNotification(Box::new(
                    ServerNotification::ServerRequestResolved(
                        codex_app_server_protocol::ServerRequestResolvedNotification {
                            thread_id: current.to_string(),
                            request_id: AppServerRequestId::Integer(2),
                        },
                    ),
                )),
            },
        )
        .await;
        assert!(!app.chat_widget.has_active_modal());
        assert!(
            !app.threads
                .pending_app_server_requests
                .contains_server_request(&source_approval)
        );
        app.chat_widget.insert_str("destination draft");
        let rendered = render_bottom_popup(&app.chat_widget, /*width*/ 80);
        let composer = rendered
            .lines()
            .find(|line| line.contains("destination draft"))
            .expect("destination composer is visible")
            .trim();
        insta::assert_snapshot!(composer, @"› destination draft");
        app.resume_backend_session(
            &mut tui,
            &mut backends,
            crate::resume_picker::SessionTarget {
                backend_id: source_id,
                path: None,
                thread_id: current,
                cwd: Some(app.config.cwd.to_path_buf()),
                history_mode: None,
            },
        )
        .await?;
        assert!(app.chat_widget.custom_statusline_enabled());
        assert!(
            app.threads
                .pending_app_server_requests
                .contains_server_request(&source_approval)
        );
        assert!(
            !app.threads
                .pending_app_server_requests
                .contains_server_request(&resolved_approval)
        );
        assert!(
            !app.threads
                .overview
                .dispatched_requests
                .contains_key(&current)
        );
        let op = AppCommand::ExecApproval {
            id: "command".into(),
            turn_id: None,
            decision: codex_app_server_protocol::CommandExecutionApprovalDecision::Decline,
        };
        assert!(app.try_resolve_app_server_request(current, &op).await?);
        assert!(!app.try_resolve_app_server_request(current, &op).await?);
        let reply = tokio::time::timeout(std::time::Duration::from_secs(/*secs*/ 5), async {
            loop {
                if let Some(reply) =
                    recorded_params(&source_requests, "server/request/response").pop()
                {
                    break reply;
                }
                tokio::task::yield_now().await;
            }
        })
        .await?;
        assert_eq!(reply, serde_json::json!({"decision":"decline"}));
        assert!(recorded_params(&destination_requests, "server/request/response").is_empty());
    }
    backends.shutdown().await?;
    source_proxy.await??;
    destination_proxy.await??;
    Ok(())
}

#[tokio::test]
async fn backend_handoff_restores_a_live_blank_session_without_resuming_it() -> Result<()> {
    check_retained_draft_handoff(
        /*saved_history*/ false,
        HistoryCapabilities::Current,
        /*retained_blank*/ true,
    )
    .await
}

#[tokio::test]
async fn backend_handoff_restores_a_live_blank_session_on_an_older_server() -> Result<()> {
    let capabilities = HistoryCapabilities::LegacyOnly;
    check_retained_draft_handoff(
        /*saved_history*/ false,
        capabilities,
        /*retained_blank*/ true,
    )
    .await
}

#[tokio::test]
async fn backend_handoff_falls_back_when_the_first_turn_page_is_unsupported() -> Result<()> {
    check_retained_draft_handoff(
        /*saved_history*/ false,
        HistoryCapabilities::FirstTurnPageUnsupported,
        /*retained_blank*/ true,
    )
    .await
}

#[tokio::test]
async fn backend_handoff_reads_saved_turns_instead_of_reusing_a_stale_blank() -> Result<()> {
    check_retained_draft_handoff(
        /*saved_history*/ true,
        HistoryCapabilities::Current,
        /*retained_blank*/ true,
    )
    .await
}

#[tokio::test]
async fn backend_handoff_keeps_resumed_settings_for_populated_task_draft() -> Result<()> {
    check_retained_draft_handoff(
        /*saved_history*/ true,
        HistoryCapabilities::Current,
        /*retained_blank*/ false,
    )
    .await
}

#[tokio::test]
async fn same_backend_reopen_recovers_history_for_a_stale_blank() -> Result<()> {
    let (mut app, mut events, _ops) = make_test_app_with_channels().await;
    let model = core_test_support::responses::start_mock_server().await;
    app_test_support::MockResponsesConfig::new(&model.uri()).write(&app.config.codex_home)?;
    crate::legacy_core::config::set_project_trust_level(
        &app.config.codex_home,
        app.config.cwd.as_path(),
        codex_protocol::config_types::TrustLevel::Trusted,
    )
    .map_err(std::io::Error::other)?;
    app.config = app
        .rebuild_config_for_cwd(app.config.cwd.to_path_buf())
        .await?;
    let mut server =
        boxed_future!(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let blank = server.start_thread(&app.config).await?;
    let thread_id = blank.session.thread_id;
    app.claim_thread_owner(server.backend_id().thread(thread_id))?;
    app.threads.overview.blank_sessions.insert(thread_id, blank);

    // Returning to the backend through another task leaves this cached blank untouched.
    let other = server.start_thread(&app.config).await?;
    let other_id = other.session.thread_id;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    app.enqueue_primary_thread_session(other.session, other.turns)
        .await?;
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
    assert_eq!(app.current_displayed_thread_id(), Some(other_id));

    // The helper consumes the turn notifications without delivering them to App.
    let prompt = "Sent while the backend was parked";
    side_chat_policy_tests::ask(&mut server, &model, thread_id, prompt).await?;
    assert!(app.threads.overview.blank_sessions.contains_key(&thread_id));
    let mut expected_mode = app.chat_widget.effective_collaboration_mode();
    app.chat_widget.set_model("stale-model");
    app.chat_widget.apply_external_edit("saved draft".into());
    let draft = app.chat_widget.capture_thread_input_state().unwrap();
    app.threads
        .input_states
        .insert(app.thread_view_key(thread_id), draft);
    expected_mode.mode = ModeKind::Plan;
    expected_mode.settings.developer_instructions = Some("Updated by the other client".into());
    assert!(
        server
            .thread_settings_update(ThreadSettingsUpdateParams {
                thread_id: thread_id.to_string(),
                collaboration_mode: Some(expected_mode.clone()),
                ..Default::default()
            })
            .await?
    );
    let _ = next_thread_settings_updated(&mut server, thread_id).await;

    boxed_future!(app.select_agents_overview_thread(&mut tui, &mut server, thread_id)).await?;
    assert_eq!(app.current_displayed_thread_id(), Some(thread_id));
    let history = boxed_future!(active_reconnect::drain_history(
        &mut app,
        &mut tui,
        &mut server,
        &mut events
    ))
    .await?;
    assert!(history.contains(prompt), "{history}");
    assert_eq!(app.chat_widget.composer_text_with_pending(), "saved draft");
    assert_eq!(
        app.chat_widget.effective_collaboration_mode(),
        expected_mode
    );
    assert!(!app.threads.overview.blank_sessions.contains_key(&thread_id));
    server.shutdown().await?;
    Ok(())
}

async fn check_retained_draft_handoff(
    saved_history: bool,
    history_capabilities: HistoryCapabilities,
    retained_blank: bool,
) -> Result<()> {
    let (mut app, mut events, _ops) = make_test_app_with_channels().await;
    let model = responses::start_mock_server().await;
    responses::mount_sse_once(&model, responses::sse_completed("ok")).await;
    app_test_support::MockResponsesConfig::new(&model.uri()).write(&app.config.codex_home)?;
    app.config = app
        .rebuild_config_for_cwd(app.config.cwd.to_path_buf())
        .await?;
    let source = crate::start_embedded_app_server_for_picker(&app.config).await?;
    let (mut destination, requests, proxy) = start_recording_app_server_with_history(
        &app.config,
        history_capabilities,
        /*blocked_thread_list*/ None,
        /*failed_thread_name*/ None,
        crate::app_server_session::ThreadParamsMode::Embedded,
        LoaderOverrides::without_managed_config_for_tests(),
    )
    .await?;
    let destination_id = destination.backend_id();
    let mut blank = if saved_history {
        let timestamp = "2025-01-05T12-00-00";
        let thread_id = create_fake_rollout(
            &app.config.codex_home,
            timestamp,
            "2025-01-05T12:00:00Z",
            "Sent while the backend was parked",
            Some(&app.config.model_provider_id),
            /*git_info*/ None,
        )
        .expect("materialize the retained thread");
        let path = app_test_support::rollout_path(&app.config.codex_home, timestamp, &thread_id);
        let contents = std::fs::read_to_string(&path)?;
        let (metadata, history) = contents.split_once('\n').expect("rollout with history");
        let mut metadata: serde_json::Value = serde_json::from_str(metadata)?;
        metadata["payload"]["cwd"] = serde_json::to_value(&app.config.cwd)?;
        std::fs::write(path, format!("{metadata}\n{history}"))?;
        let thread_id = ThreadId::from_string(&thread_id)?;
        destination
            .resume_thread(
                &app.local_settings,
                app.config.clone(),
                thread_id,
                crate::app_server_session::ResumeModelSettings::PreserveExistingThread,
            )
            .await?
    } else {
        destination.start_thread(&app.config).await?
    };
    let thread_id = blank.session.thread_id;
    let mut server_mode = blank.session.collaboration_mode.as_deref().cloned();
    let initial_policy = blank.session.approval_policy;
    blank.turns.clear();
    let resume_count = recorded_params(&requests, "thread/resume").len();
    let target = crate::resume_picker::SessionTarget {
        backend_id: destination_id,
        path: None,
        thread_id,
        cwd: Some(app.config.cwd.to_path_buf()),
        history_mode: None,
    };
    app.claim_thread_owner(destination_id.thread(thread_id))?;
    if retained_blank {
        // A changed configuration can leave only the idle store and the blank-session fallback.
        let store = crate::app::thread_events::ThreadEventStore::new_with_session(
            /*capacity*/ 1,
            blank.session.clone(),
            Vec::new(),
        );
        app.threads.parked_stores.insert(
            destination_id.thread(thread_id),
            crate::app::backend_threads::ParkedSubscription::new(Arc::new(
                tokio::sync::Mutex::new(store),
            )),
        );
        app.threads.overview.blank_sessions.insert(thread_id, blank);
    }
    if !saved_history {
        app.threads.overview.draft_cloud_environments.insert(
            thread_id,
            (
                destination_id,
                codex_app_server_client::SavedEnvironment {
                    id: "asenvcfg_rust".into(),
                    name: "Saved Rust".into(),
                    workspace_shared: false,
                },
            ),
        );
    }
    app.chat_widget
        .restore_user_message_to_composer("draft for the retained task".into());
    let parked_policy = (!saved_history && history_capabilities == HistoryCapabilities::Current)
        .then_some(if initial_policy == AskForApproval::Never {
            AskForApproval::OnRequest
        } else {
            AskForApproval::Never
        });
    if saved_history {
        app.chat_widget.set_model("old-model");
    }
    if parked_policy.is_some() {
        server_mode = Some(app.chat_widget.effective_collaboration_mode());
    }
    let collaboration_mode = if saved_history || parked_policy.is_some() {
        let mode = server_mode.as_mut().expect("test has a mode to update");
        mode.mode = ModeKind::Plan;
        mode.settings.developer_instructions = Some("Instructions from the parked task".into());
        if parked_policy.is_some() {
            mode.settings.reasoning_effort = Some(ReasoningEffortConfig::High);
        }
        Some(mode.clone())
    } else {
        None
    };
    let retained = app.chat_widget.capture_thread_input_state().unwrap();
    app.chat_widget
        .restore_user_message_to_composer("draft for the displayed task".into());
    app.backend_registry.connect(&source);
    app.backend_registry.connect(&destination);
    app.bind_test_backend(source.backend_id());
    let mut backends = BackendSessions::from_initial(source, vec![destination]);
    let destination_slot = backends
        .slot(destination_id)
        .expect("registered destination");
    app.threads
        .input_states
        .insert(destination_id.thread(thread_id), retained);
    let outgoing = app.selected_backend_id();

    // Both the live blank and the loaded thread can have newer server permissions.
    let check_permissions = history_capabilities == HistoryCapabilities::Current;
    let mut parked_profile = PermissionProfile::workspace_write();
    if collaboration_mode.is_some() || parked_policy.is_some() {
        let destination = backends.session_at_mut(destination_slot);
        let settings = ThreadSettingsUpdateParams {
            thread_id: thread_id.to_string(),
            collaboration_mode,
            effort: parked_policy.map(|_| ReasoningEffortConfig::High),
            approval_policy: parked_policy,
            permissions: check_permissions.then(|| {
                if retained_blank {
                    ":read-only"
                } else {
                    ":workspace"
                }
                .into()
            }),
            approvals_reviewer: check_permissions
                .then_some(codex_app_server_protocol::ApprovalsReviewer::User),
            ..Default::default()
        };
        assert!(destination.thread_settings_update(settings).await?);
        let update = next_thread_settings_updated(destination, thread_id).await;
        if !retained_blank {
            // The parked selection was made in a different workspace.
            let parked_cwd = PathUri::from_abs_path(&app.config.cwd.join("parked"));
            parked_profile = update
                .thread_settings
                .sandbox_policy
                .permission_profile_for_cwd(&parked_cwd)?;
        }
        if parked_policy.is_some() {
            let event = AppServerEvent::ServerNotification(Box::new(
                ServerNotification::ThreadSettingsUpdated(update),
            ));
            let event = AppServerSessionEvent {
                backend_id: destination_id,
                event,
            };
            let destination = backends.session_at(destination_slot);
            app.handle_polled_backend_event(destination, event).await;
        } else if saved_history && retained_blank {
            // A formerly blank thread must ignore settings cached before it acquired history.
            let mut stale_update = update;
            stale_update.thread_settings.model = "old-model".into();
            app.threads
                .input_states
                .get_mut(&destination_id.thread(thread_id))
                .unwrap()
                .pending_thread_settings = Some(stale_update);
        }
    }
    let mut settings = app.backend_settings();
    if check_permissions {
        settings.runtime.permission_profile = Some(RuntimePermissionProfileOverride {
            active_permission_profile: Some(ActivePermissionProfile::new(":workspace")),
            permission_profile: parked_profile,
            ..RuntimePermissionProfileOverride::from_config(&settings.config)
        });
        if parked_policy.is_some() {
            settings.runtime.approval_policy =
                Some(RuntimeApprovalPolicyOverride::Explicit(initial_policy));
            settings.runtime.approvals_reviewer = Some(ApprovalsReviewer::AutoReview);
        }
    }
    backends.settings.insert(destination_id, settings);
    if history_capabilities == HistoryCapabilities::LegacyOnly {
        app.app_server_target = AppServerTarget::Cloud;
        app.bind_thread_view(/*thread_id*/ None);
        assert!(app.begin_reconnect());
    }

    app.agents_overview.initialized.insert(outgoing);
    app.agents_overview.show_more_backends.insert(outgoing);
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let pages_before = recorded_params(&requests, "thread/turns/list").len();
    let reads_before = recorded_params(&requests, "thread/read").len();
    app.resume_backend_session(&mut tui, &mut backends, target)
        .await?;

    assert_eq!(
        app.selected_backend_id(),
        destination_id,
        "handoff errors: {:?}; reads: {:?}; pages: {:?}; resumes: {:?}",
        std::iter::from_fn(|| events.try_recv().ok())
            .filter_map(|event| match event {
                AppEvent::InsertHistoryCell(cell) =>
                    Some(lines_to_single_string(&cell.raw_lines())),
                _ => None,
            })
            .collect::<Vec<_>>(),
        recorded_params(&requests, "thread/read"),
        recorded_params(&requests, "thread/turns/list"),
        recorded_params(&requests, "thread/resume"),
    );
    assert_eq!(
        app.backend_registry.request_handle(outgoing).is_some(),
        history_capabilities != HistoryCapabilities::LegacyOnly,
    );
    assert_eq!(
        app.thread_views.current_key(),
        Some(destination_id.thread(thread_id))
    );
    assert!(
        app.backend_registry
            .request_handle(destination_id)
            .is_some()
    );
    assert!(app.agents_overview.initialized.contains(&outgoing));
    assert!(!app.agents_overview.initialized.contains(&destination_id));
    assert!(
        !app.agents_overview
            .show_more_backends
            .contains(&destination_id)
    );
    assert_eq!(app.chat_widget.thread_id(), Some(thread_id));
    if !saved_history {
        let draft = app.backend_draft().expect("restored blank draft");
        assert_eq!(
            app.threads
                .overview
                .draft_cloud_environments
                .get(&draft)
                .map(|(_, env)| env.name.as_str()),
            Some("Saved Rust"),
        );
    }
    if saved_history || parked_policy.is_some() {
        assert_eq!(
            app.chat_widget.effective_collaboration_mode(),
            server_mode.unwrap()
        );
    }
    if let Some(parked_policy) = parked_policy {
        let policy = &app.chat_widget.config_ref().permissions.approval_policy;
        assert_eq!(AskForApproval::from(policy.value()), parked_policy);
    }
    assert_eq!(
        app.chat_widget.composer_text_with_pending(),
        "draft for the retained task"
    );
    let page_probe_count = recorded_params(&requests, "thread/turns/list")[pages_before..]
        .iter()
        .filter(|params| params["limit"] == 1)
        .count();
    // The saved-history case uses a legacy rollout even on the current server.
    assert_eq!(
        page_probe_count,
        usize::from(
            !saved_history
                && matches!(
                    history_capabilities,
                    HistoryCapabilities::Current | HistoryCapabilities::FirstTurnPageUnsupported
                )
        )
    );
    if retained_blank
        && (page_probe_count == 0
            || history_capabilities == HistoryCapabilities::FirstTurnPageUnsupported)
    {
        assert!(
            recorded_params(&requests, "thread/read")[reads_before..]
                .iter()
                .any(|params| params["includeTurns"] == true)
        );
    }
    assert_eq!(
        recorded_params(&requests, "thread/resume").len(),
        resume_count + usize::from(saved_history),
    );
    assert_eq!(
        app.threads.overview.blank_sessions.contains_key(&thread_id),
        !saved_history,
    );
    if check_permissions {
        let destination = backends.session_at_mut(destination_slot);
        if !retained_blank {
            // The loaded thread confirmed the explicit choice. Now deliver a
            // conflicting update that reached the TUI only after activation.
            let config = app.chat_widget.config_ref();
            assert_eq!(
                config.permissions.active_permission_profile(),
                Some(ActivePermissionProfile::new(":workspace"))
            );
            assert_eq!(app.backend_settings().runtime.permission_profile, None);
            assert!(
                destination
                    .thread_settings_update(ThreadSettingsUpdateParams {
                        thread_id: thread_id.to_string(),
                        permissions: Some(":read-only".into()),
                        ..Default::default()
                    })
                    .await?
            );
            let update = next_thread_settings_updated(destination, thread_id).await;
            app.enqueue_thread_notification(
                thread_id,
                ServerNotification::ThreadSettingsUpdated(update),
            )
            .await?;
        }
        let widget = app.chat_widget.config_ref();
        assert_eq!(
            widget.permissions.active_permission_profile(),
            Some(ActivePermissionProfile::new(":read-only"))
        );
        let saved = app.backend_settings();
        assert_eq!(saved.runtime.approval_policy, None);
        assert_eq!(saved.runtime.approvals_reviewer, None);
        assert_eq!(saved.runtime.permission_profile, None);
        assert_eq!(
            saved.config.permissions.active_permission_profile(),
            widget.permissions.active_permission_profile()
        );
        if saved_history {
            let resumes = recorded_params(&requests, "thread/resume");
            assert!(resumes.last().unwrap()["permissions"].is_null());
        }
        let op = app
            .chat_widget
            .submit_user_message_as_plain_user_turn("Hello".into())
            .expect("first turn after switching back");
        app.submit_thread_op(destination, thread_id, op).await?;
        let turns = recorded_params(&requests, "turn/start");
        let turn = turns.last().expect("turn/start");
        assert!(turn["permissions"].is_null());
        assert!(turn["sandboxPolicy"].is_null());
        assert!(turn["approvalPolicy"].is_null());
        assert!(turn["approvalsReviewer"].is_null());
    }
    backends.shutdown().await?;
    proxy.await??;
    Ok(())
}

#[tokio::test]
async fn replacement_preserves_remote_launch_paths_and_older_servers() -> Result<()> {
    for (remote_cwd, capabilities) in [
        (None, HistoryCapabilities::Current),
        (Some(PathBuf::from(".")), HistoryCapabilities::Current),
        (None, HistoryCapabilities::ConfigReadUnsupported(-32601)),
        (None, HistoryCapabilities::ConfigReadUnsupported(-32600)),
    ] {
        let (mut app, _events, _ops) = make_test_app_with_channels().await;
        let model = matches!(
            capabilities,
            HistoryCapabilities::ConfigReadUnsupported(-32600)
        )
        .then_some("gpt-5.5");
        app.harness_overrides.model = model.map(str::to_owned);
        let home = tempdir()?;
        app.config.codex_home = home.path().to_path_buf().abs();
        app.config.sqlite = SqliteConfig::new_for_testing(home.path().abs());
        std::fs::write(
            home.path().join("config.toml"),
            "model = \"configured-model\"\ndeveloper_instructions = 'server instructions'\nfeatures.terminal_visualization_instructions = true\n",
        )?;
        app.enqueue_primary_thread_session(
            ThreadSessionState {
                model_provider_id: app.config.model_provider_id.clone(),
                ..test_thread_session(ThreadId::new(), app.config.cwd.to_path_buf())
            },
            Vec::new(),
        )
        .await?;
        let (server, requests, proxy) = start_recording_app_server_with_history(
            &app.config,
            capabilities,
            /*blocked_thread_list*/ None,
            /*failed_thread_name*/ None,
            crate::app_server_session::ThreadParamsMode::Remote,
            LoaderOverrides::default(),
        )
        .await?;
        let mut server = server.with_remote_cwd_override(remote_cwd.clone());
        server.bootstrap(&app.config).await?;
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
            recorded_params(&requests, "config/read"),
            vec![serde_json::json!({"cwd": ".", "includeLayers": true, "excludeOrigins": null}),]
        );
        let starts = recorded_params(&requests, "thread/start");
        assert_eq!(starts.len(), 1);
        assert_eq!(
            (&starts[0]["cwd"], &starts[0]["model"]),
            (&serde_json::json!(remote_cwd), &serde_json::json!(model)),
        );
        if matches!(capabilities, HistoryCapabilities::ConfigReadUnsupported(_)) {
            assert!(starts[0].get("serviceTier").is_none());
            assert_eq!(starts[0]["developerInstructions"], serde_json::Value::Null);
        } else {
            assert!(
                starts[0]["developerInstructions"]
                    .as_str()
                    .unwrap()
                    .starts_with("server instructions")
            );
        }
        assert_eq!(
            app.chat_widget.current_model(),
            model.unwrap_or("configured-model")
        );
        server.shutdown().await?;
        proxy.await??;
    }
    Ok(())
}

#[tokio::test]
async fn returning_to_cloud_replays_a_turn_identified_after_navigation() -> Result<()> {
    use codex_app_server_client::AppServerClient;
    use codex_app_server_client::CloudClient;
    use codex_app_server_client::CloudOperation;

    let (mut app, _, _) = make_test_app_with_channels().await;
    let owner = crate::backend_id::BackendId::new();
    let (client, mut commands, _) = CloudClient::channel(/*capacity*/ 1);
    let mut server = AppServerSession::new(
        owner,
        AppServerClient::Cloud(client),
        crate::app_server_session::ThreadParamsMode::Remote,
    );
    app.bind_test_backend(owner);
    let id = ThreadId::new();
    let session = test_thread_session(id, app.config.cwd.to_path_buf());
    app.enqueue_primary_thread_session(session.clone(), Vec::new())
        .await?;
    let ((), identified) = tokio::join!(
        app.detach_idle_threads_for_navigation(
            &mut server,
            crate::backend_id::BackendId::new().thread(id)
        ),
        async {
            let command = commands.recv().await.unwrap();
            let CloudOperation::UnsubscribeIfIdle { identified, .. } = command.operation else {
                panic!("expected the navigation probe");
            };
            command
                .response
                .send(Ok(Ok(serde_json::Value::Bool(true))))
                .unwrap();
            identified
        }
    );
    app.reset_thread_event_state().await;
    identified.send("running".into()).unwrap();
    for notification in [
        turn_started_notification(id, "running"),
        agent_message_delta_notification(id, "running", "answer", "One"),
    ] {
        app.observe_parked_root_event(
            owner,
            &AppServerEvent::ServerNotification(Box::new(notification)),
        )
        .await;
    }
    app.enqueue_primary_thread_session(session, Vec::new())
        .await?;
    let lines = app
        .chat_widget
        .active_cell_transcript_lines(/*width*/ 80)
        .unwrap_or_default();
    assert_eq!(ratatui::text::Text::from(lines).to_string(), "• One");
    Ok(())
}

#[tokio::test]
async fn fresh_session_saves_input_restored_by_a_queued_interrupt() -> Result<()> {
    use crate::app::session_lifecycle::PreparedFreshSession;
    use crate::app::session_lifecycle::ThreadAttachPresentation;
    use codex_app_server_client::AppServerClient;
    use codex_app_server_client::CloudClient;
    use codex_app_server_client::CloudOperation;

    let (mut app, _, _) = make_test_app_with_channels().await;
    let source = ThreadId::new();
    let cwd = app.config.cwd.to_path_buf();
    app.enqueue_primary_thread_session(test_thread_session(source, cwd.clone()), Vec::new())
        .await?;
    app.chat_widget.handle_server_notification(
        turn_started_notification(source, "running"),
        /*replay_kind*/ None,
    );
    app.chat_widget
        .apply_external_edit("queued follow-up".into());
    app.chat_widget.handle_key_event(KeyCode::Tab.into());
    app.chat_widget.apply_external_edit("source draft".into());
    app.enqueue_thread_notification(
        source,
        turn_completed_notification(source, "running", TurnStatus::Interrupted),
    )
    .await?;

    let mut session = test_thread_session(ThreadId::new(), cwd);
    session.model_provider_id = app.chat_widget.quota_provider_id().to_owned();
    let prepared = PreparedFreshSession {
        provider_fallback: None,
        provider_warning: None,
        thread: Box::new(crate::app::agents_overview::tests::overview_thread(
            session.thread_id,
            /*parent_thread_id*/ None,
            "",
            ThreadStatus::Idle,
        )),
        started: AppServerStartedThread {
            session,
            turns: Vec::new(),
            blocks_direct_input: false,
            task_tools_available: false,
        },
        config: app.config.clone(),
        local_settings: app.local_settings.clone(),
        saved_cloud_environment: None,
    };
    let (client, mut commands, _) = CloudClient::channel(/*capacity*/ 1);
    let mut server = AppServerSession::new(
        crate::backend_id::BackendId::new(),
        AppServerClient::Cloud(client),
        crate::app_server_session::ThreadParamsMode::Remote,
    );
    app.bind_test_backend(server.backend_id());
    let mut tui = crate::tui::test_support::make_test_tui()?;
    tokio::join!(
        crate::boxed_future!(app.adopt_fresh_session(
            &mut tui,
            &mut server,
            prepared,
            ThreadAttachPresentation::Fresh,
            /*initial_user_message*/ None,
            /*new_thread_name*/ None,
        )),
        async {
            let command = commands.recv().await.unwrap();
            assert!(
                matches!(command.operation, CloudOperation::UnsubscribeIfIdle { thread_id, .. }
                if thread_id == source.to_string())
            );
            command
                .response
                .send(Ok(Ok(serde_json::Value::Null)))
                .unwrap();
        }
    );
    let input = app
        .threads
        .input_states
        .remove(&app.thread_view_key(source))
        .unwrap();
    app.chat_widget.restore_thread_input_state(
        Some(input),
        crate::chatwidget::ThreadInputStateRestoreMode {
            preserve_in_flight_turn: false,
        },
    );
    assert_eq!(
        app.chat_widget.composer_text_with_pending(),
        "queued follow-up\nsource draft"
    );
    assert!(app.chat_widget.queued_user_message_texts().is_empty());
    Ok(())
}

#[tokio::test]
async fn create_statusline_keeps_the_draft_editable() -> Result<()> {
    let (mut app, mut events, mut ops) = make_test_app_with_channels().await;
    let cwd = app.config.codex_home.to_path_buf();
    let user_skill = cwd.join("skills/create-statusline");
    std::fs::create_dir_all(&user_skill)?;
    std::fs::write(
        user_skill.join("SKILL.md"),
        "---\nname: create-statusline\ndescription: A user skill with the same name.\n---\nUser skill.\n",
    )?;
    let source = ThreadId::new();
    app.enqueue_primary_thread_session(test_thread_session(source, cwd), Vec::new())
        .await?;
    app.chat_widget.statusline_feature_enabled = true;
    app.chat_widget.handle_server_notification(
        turn_started_notification(source, "running"),
        /*replay_kind*/ None,
    );
    app.chat_widget
        .apply_external_edit("queued follow-up".into());
    app.chat_widget.handle_key_event(KeyCode::Tab.into());
    app.chat_widget
        .apply_external_edit("Keep this draft".into());
    app.chat_widget
        .dispatch_command(crate::slash_command::SlashCommand::Statusline);
    app.chat_widget.handle_key_event(KeyCode::Down.into());
    app.chat_widget.handle_key_event(KeyCode::Enter.into());
    let create = std::iter::from_fn(|| events.try_recv().ok())
        .find(|event| matches!(event, AppEvent::CreateCustomStatusline { .. }))
        .expect("Create selected");
    app.enqueue_thread_notification(
        source,
        turn_completed_notification(source, "running", TurnStatus::Completed),
    )
    .await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    tui.pause_events();
    let mut server = crate::start_embedded_app_server_for_picker(&app.config).await?;
    app.bind_test_backend(server.backend_id());
    app.handle_event(&mut tui, &mut server, create).await?;
    assert_ne!(app.chat_widget.thread_id(), Some(source));
    let draft = app.chat_widget.composer_draft_snapshot();
    assert!(draft.text.contains("$create-statusline"));
    let home = app.config.codex_home.canonicalize()?.abs();
    let bundled_skill =
        codex_skills::system_cache_root_dir(&home).join("create-statusline/SKILL.md");
    let [binding] = draft.mention_bindings.as_slice() else {
        panic!("expected one skill binding");
    };
    assert_eq!(binding.path, bundled_skill.to_string_lossy());
    // Press-only terminals report a held Enter as another press.
    app.chat_widget.handle_key_event(KeyCode::Enter.into());
    assert_eq!(app.chat_widget.composer_draft_snapshot(), draft);
    assert!(
        !std::iter::from_fn(|| ops.try_recv().ok()).any(|op| matches!(op, Op::UserTurn { .. }))
    );
    assert!(
        !std::iter::from_fn(|| events.try_recv().ok())
            .any(|event| matches!(event, AppEvent::CodexOp(Op::UserTurn { .. })))
    );

    app.chat_widget
        .handle_key_event(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    let edited = app.chat_widget.composer_draft_snapshot();
    assert!(!edited.text.contains("$create-statusline"));
    assert!(edited.mention_bindings.is_empty());

    let input = app
        .threads
        .input_states
        .remove(&app.thread_view_key(source))
        .unwrap();
    app.chat_widget.restore_thread_input_state(
        Some(input),
        crate::chatwidget::ThreadInputStateRestoreMode {
            preserve_in_flight_turn: false,
        },
    );
    assert_eq!(
        app.chat_widget.composer_text_with_pending(),
        "Keep this draft"
    );
    assert_eq!(
        app.chat_widget.queued_user_message_texts(),
        ["queued follow-up"]
    );

    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn provider_continuation_starts_current_provider_and_drafts_saved_reference() -> Result<()> {
    use crate::app_server_session::ThreadParamsMode;
    for (mode, capabilities) in [
        (ThreadParamsMode::Embedded, HistoryCapabilities::Current),
        (ThreadParamsMode::Remote, HistoryCapabilities::Current),
        (
            ThreadParamsMode::Embedded,
            HistoryCapabilities::ThreadStartFails,
        ),
    ] {
        let (mut app, mut events, _ops) = make_test_app_with_channels().await;
        let home = tempdir()?;
        app.config.codex_home = home.path().to_path_buf().abs();
        app.config.sqlite = SqliteConfig::new_for_testing(home.path().abs());
        std::fs::write(
            home.path().join("config.toml"),
            "model = 'current-model'\n[tui]\nresume_cwd = 'current'\n",
        )?;
        crate::legacy_core::config::set_project_trust_level(
            home.path(),
            app.config.cwd.as_path(),
            codex_protocol::config_types::TrustLevel::Trusted,
        )
        .map_err(std::io::Error::other)?;
        let source_id = ThreadId::from_string(
            &create_fake_rollout(
                home.path(),
                "2025-01-05T12-00-00",
                "2025-01-05T12:00:00Z",
                "Saved provider history",
                Some("old-provider"),
                /*git_info*/ None,
            )
            .map_err(|err| color_eyre::eyre::eyre!(err.to_string()))?,
        )?;
        let (mut server, requests, proxy) = start_recording_app_server_with_history(
            &app.config,
            capabilities,
            /*blocked_thread_list*/ None,
            /*failed_thread_name*/ None,
            mode,
            LoaderOverrides::default(),
        )
        .await?;
        server
            .thread_set_name(source_id, "Launch readiness".into())
            .await?;
        let mut tui = crate::tui::test_support::make_test_tui()?;
        tui.set_owned_screen(matches!(mode, ThreadParamsMode::Embedded))?;
        let target = crate::resume_picker::SessionTarget {
            backend_id: server.backend_id(),
            path: None,
            thread_id: source_id,
            cwd: None,
            history_mode: None,
        };
        app.resume_target_session(&mut tui, &mut server, target)
            .await?;
        assert!(app.chat_widget.has_provider_error());
        let path = app.chat_widget.rollout_path().expect("saved history path");
        let original_history = std::fs::read(&path)?;
        while events.try_recv().is_ok() {}
        app.handle_tui_event(
            &mut tui,
            &mut server,
            TuiEvent::Key(KeyCode::Char('c').into()),
        )
        .await?;
        let action = std::iter::from_fn(|| events.try_recv().ok())
            .find(|event| matches!(event, AppEvent::ContinueProviderChat { .. }))
            .expect("c starts a continuation");
        Box::pin(app.handle_event(&mut tui, &mut server, action)).await?;
        if capabilities == HistoryCapabilities::ThreadStartFails {
            assert_eq!(app.chat_widget.thread_id(), Some(source_id));
            assert!(app.chat_widget.has_provider_error());
        } else {
            let new_id = app.chat_widget.thread_id().expect("new thread");
            assert_ne!(new_id, source_id);
            assert!(!app.chat_widget.has_provider_error());
            assert_eq!(app.chat_widget.current_model(), "current-model");
            assert_eq!(
                app.root_session().await.unwrap().model_provider_id,
                "openai"
            );
            let mut submissions = Vec::new();
            while let Ok(event) = events.try_recv() {
                match event {
                    AppEvent::SubmitThreadOp {
                        thread_id,
                        op: Op::UserTurn { items, .. },
                    } => {
                        assert_eq!(thread_id, new_id);
                        submissions.push(items);
                    }
                    AppEvent::CodexOp(Op::UserTurn { items, .. }) => submissions.push(items),
                    event => {
                        Box::pin(app.handle_event(&mut tui, &mut server, event)).await?;
                    }
                }
            }
            assert!(submissions.is_empty());
            let expected_draft = format!(
                "Read “Launch readiness” and let’s continue where we left off.\n\nSaved conversation: {}",
                path.display()
            );
            assert_eq!(app.chat_widget.composer_text_with_pending(), expected_draft);
            let composer_lines = render_bottom_popup(&app.chat_widget, /*width*/ 80)
                .lines()
                .take(2)
                .collect::<Vec<_>>()
                .join("\n");
            insta::assert_snapshot!("provider_continuation_draft", composer_lines);
            // A repeated queued key cannot create a second chat or send into the original.
            Box::pin(app.handle_event(
                &mut tui,
                &mut server,
                AppEvent::ContinueProviderChat {
                    thread_id: source_id,
                },
            ))
            .await?;
            assert_eq!(app.chat_widget.thread_id(), Some(new_id));
            assert_eq!(app.chat_widget.composer_text_with_pending(), expected_draft);

            let edited_draft = format!("{expected_draft}\n\nFocus on the remaining launch checks.");
            app.chat_widget.apply_external_edit(edited_draft.clone());
            app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(KeyCode::Enter.into()))
                .await?;
            while let Ok(event) = events.try_recv() {
                match event {
                    AppEvent::SubmitThreadOp {
                        thread_id,
                        op: Op::UserTurn { items, .. },
                    } => {
                        assert_eq!(thread_id, new_id);
                        submissions.push(items);
                    }
                    AppEvent::CodexOp(Op::UserTurn { items, .. }) => submissions.push(items),
                    event => {
                        Box::pin(app.handle_event(&mut tui, &mut server, event)).await?;
                    }
                }
            }
            assert_eq!(
                submissions,
                vec![vec![codex_app_server_protocol::UserInput::Text {
                    text: edited_draft,
                    text_elements: Vec::new(),
                }]]
            );
            assert_eq!(app.chat_widget.composer_text_with_pending(), "");
        }
        assert_eq!(recorded_params(&requests, "thread/start").len(), 1);
        assert!(recorded_params(&requests, "turn/start").is_empty());
        assert_eq!(std::fs::read(&path)?, original_history);
        tui.set_owned_screen(/*owned*/ false)?;
        server.shutdown().await?;
        proxy.await??;
    }
    Ok(())
}

#[tokio::test]
async fn backend_cycling_waits_for_foreground_and_parked_voice_calls() -> Result<()> {
    for parked in [false, true] {
        let (mut app, mut events, _ops) = make_test_app_with_channels().await;
        let source = crate::start_embedded_app_server_for_picker(&app.config).await?;
        let destination = crate::start_embedded_app_server_for_picker(&app.config).await?;
        let source_id = source.backend_id();
        let destination_id = destination.backend_id();
        let thread_id = ThreadId::new();
        app.enqueue_primary_thread_session(
            test_thread_session(thread_id, app.config.cwd.to_path_buf()),
            Vec::new(),
        )
        .await?;
        assert!(app.backend_draft().is_some());
        crate::chatwidget::activate_voice_for_thread(&mut app.chat_widget, thread_id);
        if parked {
            let (visible, _, visible_events, _) =
                crate::chatwidget::tests::make_chatwidget_manual_with_sender().await;
            app.background_voice = Some(std::mem::replace(&mut app.chat_widget, visible).into());
            events = visible_events;
        }
        app.chat_widget
            .restore_user_message_to_composer("keep draft".into());
        assert!(app.backend_draft().is_none());
        app.bind_test_backend(source.backend_id());
        let mut backends = BackendSessions::from_initial(source, vec![destination]);
        let mut tui = crate::tui::test_support::make_test_tui()?;
        let error = app
            .start_new_session_on_other_backend(
                &mut tui,
                &mut backends,
                destination_id,
                crate::app::backend_selection::NewBackendSession::CarryDraft,
            )
            .await
            .unwrap_err();
        insta::allow_duplicates! {
            insta::assert_snapshot!(error, @"End the voice call before switching.");
        }
        while events.try_recv().is_ok() {}
        app.resume_backend_session(
            &mut tui,
            &mut backends,
            crate::resume_picker::SessionTarget {
                backend_id: destination_id,
                path: None,
                thread_id: ThreadId::new(),
                cwd: None,
                history_mode: None,
            },
        )
        .await?;
        insta::allow_duplicates! {
            insta::assert_snapshot!(next_history_message(&mut events), @"■ End the voice call before switching.");
        }
        assert_eq!(app.selected_backend_id(), source_id);
        assert_eq!(app.voice_owner_thread_id(), Some(thread_id));
        assert_eq!(app.chat_widget.composer_text_with_pending(), "keep draft");
        backends.shutdown().await?;
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn cloud_switch_wait_keeps_draft_editable_without_submitting_to_local() -> Result<()> {
    use crate::app::cloud_switch_wait::ClipboardHandoff;
    use crate::app::cloud_switch_wait::wait_for_cloud_switch;

    let (mut app, mut app_events, mut operations) = make_test_app_with_channels().await;
    let session = test_thread_session(ThreadId::new(), app.config.cwd.to_path_buf());
    app.configure_test_session(session);
    app.chat_widget
        .set_new_backend_control(Some("Cloud".into()), /*cloud_environment_name*/ None);
    app.chat_widget
        .apply_external_edit("/review first draft".into());
    app.keymap
        .composer
        .queue
        .push(crate::key_hint::plain(KeyCode::Char('q')));
    app.update_chat_keymap(codex_config::types::TuiKeymap::default());
    while operations.try_recv().is_ok() {}
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let (finish_tx, finish_rx) = tokio::sync::oneshot::channel();
    let late_input_at = std::cell::Cell::new(None);
    let input = [
        TuiEvent::Key(KeyCode::Enter.into()),
        TuiEvent::Key(KeyCode::Esc.into()),
        TuiEvent::Key(KeyCode::Char('q').into()),
        TuiEvent::Key(KeyEvent::new(KeyCode::Down, KeyModifiers::SHIFT)),
        TuiEvent::Key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL)),
        TuiEvent::Key(KeyCode::Char('b').into()),
        TuiEvent::Paste(" more".into()),
        TuiEvent::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT)),
        TuiEvent::Key(KeyCode::Char('a').into()),
        TuiEvent::Key(KeyCode::Char('a').into()),
    ];
    let paste_keys = [
        KeyCode::Char('b'),
        KeyCode::Char('b'),
        KeyCode::Tab,
        KeyCode::Char('c'),
        KeyCode::Char('c'),
        KeyCode::Char('?'),
    ];
    let events = tokio_stream::iter(input)
        .chain(futures::stream::once(async move {
            finish_tx.send(()).expect("finish Cloud switch");
            TuiEvent::Draw
        }))
        .chain(futures::stream::once(async {
            tokio::time::sleep(std::time::Duration::from_millis(70)).await;
            TuiEvent::Draw
        }))
        .chain(futures::stream::once(async {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            late_input_at.set(Some(std::time::Instant::now()));
            TuiEvent::Key(KeyCode::Enter.into())
        }))
        .chain(tokio_stream::iter(
            paste_keys.map(|key| TuiEvent::Key(key.into())),
        ));
    let result = wait_for_cloud_switch(
        &mut app,
        &mut tui,
        async {
            finish_rx.await.expect("release Cloud switch");
            Err::<(), _>("Cloud unavailable")
        },
        Box::pin(events),
        ClipboardHandoff::SettleBeforeNextView,
    )
    .await;

    assert_eq!(result, Err("Cloud unavailable"));
    let rendered = buffer_text(tui.terminal.previous_buffer());
    insta::assert_snapshot!(
        rendered
            .lines()
            .find(|line| line.contains("Cloud conversation did not open"))
            .unwrap_or_default()
            .trim(),
        @"Cloud conversation did not open draft kept"
    );
    let draft = app.chat_widget.composer_draft_snapshot();
    assert_eq!(draft.text, "/review first draft more\naa\nbb\tcc?");
    assert!(
        draft.last_composer_activity_at
            >= Some(late_input_at.get().expect("late input was delivered"))
    );
    assert!(operations.try_recv().is_err());
    assert!(
        !std::iter::from_fn(|| app_events.try_recv().ok()).any(|event| matches!(
            event,
            AppEvent::CodexOp(AppCommand::UserTurn { .. }) | AppEvent::UpdateReasoningEffort(_)
        ))
    );
    Ok(())
}

#[tokio::test]
async fn cloud_switch_wait_quits_on_ctrl_c_before_adopting_the_thread() -> Result<()> {
    use crate::app::cloud_switch_wait::ClipboardHandoff;
    use crate::app::cloud_switch_wait::wait_for_cloud_switch;
    use crate::app_event::ExitMode;

    for completed in [false, true] {
        let (mut app, mut app_events, _operations) = make_test_app_with_channels().await;
        let mut tui = crate::tui::test_support::make_test_tui()?;
        let operation = async {
            if !completed {
                std::future::pending::<()>().await;
            }
            Ok::<_, std::convert::Infallible>(())
        };
        let ctrl_c = TuiEvent::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        let wait = wait_for_cloud_switch(
            &mut app,
            &mut tui,
            operation,
            tokio_stream::iter([ctrl_c]).chain(tokio_stream::pending()),
            ClipboardHandoff::SettleBeforeNextView,
        );
        tokio::pin!(wait);
        assert_eq!(futures::poll!(&mut wait), std::task::Poll::Ready(Ok(None)));
        let exits: Vec<_> = std::iter::from_fn(|| app_events.try_recv().ok())
            .filter_map(|event| match event {
                AppEvent::Exit(mode) => Some(mode),
                _ => None,
            })
            .collect();
        assert_eq!(exits, [ExitMode::ShutdownFirst]);
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn cloud_switch_wait_ctrl_c_clears_buffered_draft_before_quitting() -> Result<()> {
    use crate::app::cloud_switch_wait::ClipboardHandoff;
    use crate::app::cloud_switch_wait::wait_for_cloud_switch;
    use crate::app_event::ExitMode;

    let (mut app, mut app_events, _operations) = make_test_app_with_channels().await;
    let thread_id = ThreadId::new();
    let session = test_thread_session(thread_id, app.config.cwd.to_path_buf());
    app.configure_test_session(session);
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let (send, events) = tokio::sync::mpsc::unbounded_channel();
    let ctrl_c = TuiEvent::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
    send.send(TuiEvent::Key(KeyCode::Char('a').into()))?;
    send.send(ctrl_c.clone())?;
    let wait = wait_for_cloud_switch(
        &mut app,
        &mut tui,
        std::future::pending::<Result<(), std::convert::Infallible>>(),
        tokio_stream::wrappers::UnboundedReceiverStream::new(events),
        ClipboardHandoff::SettleBeforeNextView,
    );
    tokio::pin!(wait);
    assert!(futures::poll!(&mut wait).is_pending());
    let history: Vec<_> = std::iter::from_fn(|| app_events.try_recv().ok())
        .filter_map(|event| match event {
            AppEvent::AppendMessageHistoryEntry { thread_id, text } => Some((thread_id, text)),
            AppEvent::Exit(_) => panic!("the first Ctrl+C should clear the draft"),
            _ => None,
        })
        .collect();
    assert_eq!(history, [(thread_id, "a".into())]);

    send.send(ctrl_c)?;
    assert_eq!(futures::poll!(&mut wait), std::task::Poll::Ready(Ok(None)));
    assert!(
        std::iter::from_fn(|| app_events.try_recv().ok())
            .any(|event| matches!(event, AppEvent::Exit(ExitMode::ShutdownFirst)))
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn cloud_switch_wait_routes_ctrl_d_to_the_draft_or_queues_shutdown() -> Result<()> {
    use crate::app::cloud_switch_wait::ClipboardHandoff;
    use crate::app::cloud_switch_wait::wait_for_cloud_switch;
    use crate::app_event::ExitMode;

    let (mut app, mut app_events, _operations) = make_test_app_with_channels().await;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let ctrl_d = TuiEvent::Key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
    let input = [
        TuiEvent::Key(KeyCode::Char('a').into()),
        ctrl_d.clone(), // Buffered typing counts as draft content.
        TuiEvent::Key(KeyCode::Home.into()),
        ctrl_d.clone(), // Forward-delete the draft's only character.
        ctrl_d,         // The draft is now empty.
    ];
    {
        let wait = wait_for_cloud_switch(
            &mut app,
            &mut tui,
            std::future::pending::<Result<(), std::convert::Infallible>>(),
            tokio_stream::iter(input).chain(tokio_stream::pending()),
            ClipboardHandoff::SettleBeforeNextView,
        );
        tokio::pin!(wait);
        assert!(futures::poll!(&mut wait).is_pending());
    }
    assert_eq!(app.chat_widget.composer_draft_snapshot().text, "");
    let exits: Vec<_> = std::iter::from_fn(|| app_events.try_recv().ok())
        .filter_map(|event| match event {
            AppEvent::Exit(mode) => Some(mode),
            _ => None,
        })
        .collect();
    assert_eq!(exits, [ExitMode::ShutdownFirst]);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn cloud_switch_wait_preserves_legacy_vim_escape_and_search_acceptance() -> Result<()> {
    use crate::app::cloud_switch_wait::ClipboardHandoff;
    use crate::app::cloud_switch_wait::wait_for_cloud_switch;

    let (mut app, _app_events, _operations) = make_test_app_with_channels().await;
    app.enhanced_keys_supported = false;
    app.chat_widget.toggle_vim_mode_and_notify();
    app.chat_widget.insert_str("a");
    let mut tui = crate::tui::test_support::make_test_tui()?;
    wait_for_cloud_switch(
        &mut app,
        &mut tui,
        std::future::ready(Ok::<(), std::convert::Infallible>(())),
        tokio_stream::iter([
            TuiEvent::Key(KeyCode::Char('i').into()),
            TuiEvent::Key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT)),
            TuiEvent::Paste("alpha beta".into()),
            TuiEvent::Key(KeyCode::Char('?').into()),
            TuiEvent::Key(KeyCode::Char('l').into()),
            TuiEvent::Key(KeyCode::Enter.into()),
            TuiEvent::Key(KeyCode::Char('d').into()),
            TuiEvent::Key(KeyCode::Enter.into()),
            TuiEvent::Key(KeyCode::Char('x').into()),
        ]),
        ClipboardHandoff::SettleBeforeNextView,
    )
    .await?;
    assert!(!app.chat_widget.cloud_submission_pending());
    assert_eq!(app.chat_widget.composer_draft_snapshot().text, "apha beta");
    let draft_mode = crate::bottom_pane::RestrictedInputMode::DraftHandoff;
    for (key, expected) in [
        (KeyCode::Char('u').into(), "alpha beta"),
        (
            KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
            "apha beta",
        ),
    ] {
        app.chat_widget.handle_restricted_key(key, draft_mode);
        assert_eq!(app.chat_widget.composer_draft_snapshot().text, expected);
    }
    let draft = app.chat_widget.composer_draft_snapshot();
    assert!(draft.vim_normal_mode);
    // Replace the composer as a successful Cloud switch does. Startup adoption alone
    // would return this draft to Insert, so the next x would insert instead of delete.
    let (mut destination, _app_events, _operations) = make_test_app_with_channels().await;
    destination.chat_widget.local_settings.tui.vim_mode_default = true;
    destination.chat_widget.toggle_vim_mode_and_notify();
    destination.chat_widget.restore_cloud_switch_draft(draft);
    destination
        .chat_widget
        .handle_restricted_key(KeyCode::Char('x').into(), draft_mode);
    insta::assert_snapshot!(destination.chat_widget.composer_draft_snapshot().text, @"aha beta");
    Ok(())
}

#[tokio::test]
async fn cloud_switch_wait_displays_pending_submission_hint() -> Result<()> {
    use crate::app::cloud_switch_wait::ClipboardHandoff;
    use crate::app::cloud_switch_wait::finish_failed_cloud_switch;
    use crate::app::cloud_switch_wait::wait_for_cloud_switch;

    let (mut app, _app_events, _operations) = make_test_app_with_channels().await;
    let session = test_thread_session(ThreadId::new(), app.config.cwd.to_path_buf());
    app.configure_test_session(session);
    app.chat_widget
        .set_new_backend_control(Some("Cloud".into()), /*cloud_environment_name*/ None);
    let mut tui = crate::tui::test_support::make_test_tui()?;
    {
        let wait = wait_for_cloud_switch(
            &mut app,
            &mut tui,
            std::future::pending::<Result<(), std::convert::Infallible>>(),
            tokio_stream::iter([
                TuiEvent::Key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL)),
                TuiEvent::Key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::NONE)),
                TuiEvent::Draw,
            ])
            .chain(tokio_stream::pending()),
            ClipboardHandoff::SettleBeforeNextView,
        );
        tokio::pin!(wait);
        assert!(futures::poll!(&mut wait).is_pending());
    }
    let rendered = render_bottom_popup(&app.chat_widget, /*width*/ 80);
    insta::assert_snapshot!(
        rendered
            .lines()
            .find(|line| line.contains("Connecting to Cloud"))
            .expect("Cloud connection hint")
            .trim(),
        @"Connecting to Cloud…"
    );
    app.chat_widget.apply_external_edit("/plxan it".into());
    app.chat_widget.set_composer_cursor(/*cursor*/ 4);
    wait_for_cloud_switch(
        &mut app,
        &mut tui,
        std::future::ready(Ok::<_, std::convert::Infallible>(())),
        tokio_stream::iter([
            TuiEvent::Key(KeyCode::Backspace.into()),
            TuiEvent::Key(KeyCode::Enter.into()),
            TuiEvent::Key(KeyCode::Enter.into()),
            TuiEvent::Paste("ignored while queued".into()),
        ]),
        ClipboardHandoff::ContinueEditing,
    )
    .await?;
    let draft = app.chat_widget.composer_draft_snapshot();
    assert_eq!(draft.text_elements.len(), 1);
    let rendered = render_bottom_popup(&app.chat_widget, /*width*/ 80);
    insta::assert_snapshot!(
        rendered.lines().find(|line| line.contains("Queued for Cloud")).unwrap().trim(),
        @"Queued for Cloud  · esc edit/cancel"
    );
    let _ = finish_failed_cloud_switch(&mut app, &mut tui, tokio_stream::empty()).await;
    assert!(!app.chat_widget.cloud_submission_pending());
    assert_eq!(app.chat_widget.composer_text_with_pending(), "/plan it");
    tui.pause_events();
    app.app_server_target = AppServerTarget::Cloud;
    app.chat_widget.thread_params_mode = crate::ThreadParamsMode::Cloud;
    app.chat_widget.fork_in_progress = true;
    let fork = std::future::pending::<Result<()>>();
    let wait = cloud_switch_wait::wait_for_fork(&mut app, &mut tui, fork);
    assert!(futures::poll!(std::pin::pin!(wait)).is_pending());
    let rendered = render_bottom_popup(&app.chat_widget, /*width*/ 80);
    insta::assert_snapshot!(rendered.lines().find(|line| line.contains("Forking")).unwrap().trim(), @"Forking conversation…");
    app.chat_widget.show_external_writer_thread();
    insta::assert_snapshot!(render_bottom_popup(&app.chat_widget, /*width*/ 80).trim(), @"Forking conversation…");
    Ok(())
}
