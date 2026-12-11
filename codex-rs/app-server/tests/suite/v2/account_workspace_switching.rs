//! Exercises workspace switching through the app-server's public account API.

use super::*;
use anyhow::Context;
use codex_app_server_protocol::AccountSessionsAddResponse;
use codex_app_server_protocol::AccountSessionsResponse;
use codex_app_server_protocol::CancelLoginAccountResponse;
use pretty_assertions::assert_eq;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use test_case::test_case;
use wiremock::matchers::body_json;

#[derive(Clone, Copy, PartialEq)]
enum SwitchScenario {
    Success,
    MissingWorkspace,
    DuplicateWorkspace,
    InvalidRouting,
    Unauthorized,
    PendingLogin,
    RequiresSignIn,
    BrowserSignIn,
    GovernmentWorkspace,
}

#[test_case(SwitchScenario::Success; "success_and_refresh")]
#[test_case(SwitchScenario::MissingWorkspace; "missing_workspace")]
#[test_case(SwitchScenario::DuplicateWorkspace; "duplicate_workspace")]
#[test_case(SwitchScenario::InvalidRouting; "invalid_routing")]
#[test_case(SwitchScenario::Unauthorized; "unauthorized")]
#[test_case(SwitchScenario::PendingLogin; "pending_login")]
#[test_case(SwitchScenario::RequiresSignIn; "requires_sign_in")]
#[test_case(SwitchScenario::BrowserSignIn; "sso_sign_in_and_cancel")]
#[test_case(SwitchScenario::GovernmentWorkspace; "government_workspace")]
#[tokio::test]
async fn workspace_switch_validates_and_preserves_managed_login(
    scenario: SwitchScenario,
) -> Result<()> {
    if scenario == SwitchScenario::BrowserSignIn {
        return sso_sign_in_and_cancel().await;
    }
    run_workspace_switch(scenario).await
}

// Only the browser sign-in scenario opens the fixed login callback port.
// Match the generated case name so Bazel can keep its lock users together.
#[serial(login_port)]
async fn sso_sign_in_and_cancel() -> Result<()> {
    run_workspace_switch(SwitchScenario::BrowserSignIn).await
}

async fn run_workspace_switch(scenario: SwitchScenario) -> Result<()> {
    let home = TempDir::new()?;
    let backend = MockServer::start().await;
    Mock::given(path("/backend-api/wham/settings/user"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"commit_attribution_enabled": false})),
        )
        .mount(&backend)
        .await;
    Mock::given(path("/backend-api/wham/config/bundle"))
        .respond_with(ResponseTemplate::new(/*s*/ 200).set_body_json(json!({})))
        .mount(&backend)
        .await;
    create_config_toml(
        home.path(),
        CreateConfigTomlParams {
            requires_openai_auth: Some(true),
            base_url: Some(format!("{}/v1", backend.uri())),
            chatgpt_base_url: Some(format!("{}/backend-api", backend.uri())),
            ..Default::default()
        },
    )?;
    write_models_cache(home.path()).await?;
    write_chatgpt_auth(
        home.path(),
        ChatGptAuthFixture::new("original-token")
            .email("person@example.com")
            .plan_type("plus")
            .chatgpt_user_id("user-123")
            .chatgpt_account_id(WORKSPACE_ID_INITIAL)
            .account_id(WORKSPACE_ID_INITIAL),
        AuthCredentialsStoreMode::File,
    )?;
    let original = load_file_auth(home.path())?.expect("managed auth exists");
    let inference = if scenario == SwitchScenario::Success {
        let command = json!({
            "cmd": "echo workspace-switch",
            "sandbox_permissions": "require_escalated",
            "justification": "test workspace switching during approval",
        });
        let pending = responses::sse(vec![
            responses::ev_function_call("pending-command", "exec_command", &command.to_string()),
            responses::ev_completed("old-workspace-turn"),
        ]);
        Some(
            responses::mount_response_sequence(
                &backend,
                vec![
                    responses::sse_response(pending)
                        .insert_header("x-codex-turn-state", "old-workspace-state"),
                    responses::sse_response(responses::sse_completed("new-workspace-turn")),
                ],
            )
            .await,
        )
    } else {
        None
    };
    let access_token = encode_id_token(
        &ChatGptIdTokenClaims::new()
            .chatgpt_user_id("user-123")
            .chatgpt_account_id(WORKSPACE_ID_SECOND_ALLOWED)
            .plan_type("business"),
    )?;
    let rejected_before_exchange = matches!(
        scenario,
        SwitchScenario::PendingLogin
            | SwitchScenario::RequiresSignIn
            | SwitchScenario::BrowserSignIn
            | SwitchScenario::GovernmentWorkspace
    );
    Mock::given(method("POST"))
        .and(path("/backend-api/accounts/switch-workspace-token"))
        .and(header("authorization", "Bearer original-token"))
        .and(body_json(
            json!({"workspace_id": WORKSPACE_ID_SECOND_ALLOWED}),
        ))
        .respond_with(
            ResponseTemplate::new(/*s*/ 200).set_body_json(json!({"access_token": access_token})),
        )
        .expect(u64::from(!rejected_before_exchange))
        .mount(&backend)
        .await;
    let refresh_url = format!("{}/oauth/token", backend.uri());
    let source = json!({
        "id": WORKSPACE_ID_INITIAL,
        "workspace_backend_origin": "https://chatgpt.com",
        "account_routing_override": "NO_CONSTRAINT",
    });
    let mut target = json!({
        "id": WORKSPACE_ID_SECOND_ALLOWED,
        "workspace_backend_origin": "https://chatgpt.com",
        "account_routing_override": "NO_CONSTRAINT",
        "can_access_with_session": !matches!(scenario, SwitchScenario::RequiresSignIn | SwitchScenario::BrowserSignIn),
        "sso_connection_name": "test-enterprise",
        "is_fedramp_compliant_workspace": scenario == SwitchScenario::GovernmentWorkspace,
    });
    Mock::given(path("/backend-api/wham/accounts/check"))
        .and(header("chatgpt-account-id", WORKSPACE_ID_INITIAL))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"accounts": [source, target]})),
        )
        .mount(&backend)
        .await;
    let target_memberships = match scenario {
        SwitchScenario::MissingWorkspace => vec![],
        SwitchScenario::DuplicateWorkspace => vec![target.clone(), target],
        SwitchScenario::InvalidRouting => {
            target["workspace_backend_origin"] = json!("invalid");
            vec![target]
        }
        _ => vec![target],
    };
    let response = if scenario == SwitchScenario::Unauthorized {
        ResponseTemplate::new(401)
    } else {
        ResponseTemplate::new(200).set_body_json(json!({"accounts": target_memberships}))
    };
    Mock::given(path("/backend-api/wham/accounts/check"))
        .and(header("chatgpt-account-id", WORKSPACE_ID_SECOND_ALLOWED))
        .respond_with(response)
        .mount(&backend)
        .await;
    let original_token = encode_id_token(
        &ChatGptIdTokenClaims::new()
            .chatgpt_user_id("user-123")
            .chatgpt_account_id(WORKSPACE_ID_INITIAL)
            .plan_type("plus"),
    )?;
    Mock::given(path("/backend-api/accounts/switch-workspace-token"))
        .and(body_json(json!({"workspace_id": WORKSPACE_ID_INITIAL})))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"access_token":original_token})),
        )
        .expect(u64::from(
            !rejected_before_exchange && scenario != SwitchScenario::Success,
        ))
        .mount(&backend)
        .await;
    Mock::given(path("/oauth/token"))
        .respond_with(if scenario == SwitchScenario::Unauthorized {
            ResponseTemplate::new(401).set_body_json(json!({"error": "invalid_grant"}))
        } else {
            ResponseTemplate::new(200).set_body_json(
                json!({"access_token": access_token, "refresh_token": "rotated-refresh-token"}),
            )
        })
        .mount(&backend)
        .await;
    mock_device_code_usercode(&backend, /*interval_seconds*/ 1).await;
    mock_device_code_token_failure(&backend, /*status*/ 404).await;
    let issuer = backend.uri();
    let mut app = TestAppServer::builder()
        .with_codex_home(home.path())
        .with_env_overrides(&[
            ("OPENAI_API_KEY", None),
            (
                codex_login::REFRESH_TOKEN_URL_OVERRIDE_ENV_VAR,
                Some(refresh_url.as_str()),
            ),
            (LOGIN_ISSUER_ENV_VAR, Some(issuer.as_str())),
        ])
        .build_initialized()
        .await?;
    let id = app
        .send_request(
            "accountSession/list",
            Some(json!({
                "refreshWorkspaceMetadata": scenario == SwitchScenario::Success,
            })),
        )
        .await?;
    let listed: AccountSessionsResponse = app.read_response(id).await?;
    let session_id = listed.active_session_id.expect("active managed session");
    assert_eq!(session_id, "user-123");
    assert_eq!(listed.sessions.len(), 1);
    let session = &listed.sessions[0];
    assert_eq!(session.session_id, session_id);
    assert_eq!(session.user_id.as_deref(), Some("user-123"));
    assert_eq!(
        session.selected_workspace_account_id.as_deref(),
        Some(WORKSPACE_ID_INITIAL)
    );
    assert!(
        session
            .workspaces
            .iter()
            .any(|workspace| workspace.account_id == WORKSPACE_ID_INITIAL)
    );
    let login_id = if scenario == SwitchScenario::PendingLogin {
        let id = app.send_login_account_chatgpt_device_code_request().await?;
        let LoginAccountResponse::ChatgptDeviceCode { login_id, .. } =
            app.read_response(id).await?
        else {
            bail!("expected device login");
        };
        Some(login_id)
    } else {
        None
    };
    let thread_id = if scenario == SwitchScenario::Success {
        let id = app
            .send_thread_start_request_with_auto_env(codex_app_server_protocol::ThreadStartParams {
                model: Some("mock-model".into()),
                approval_policy: Some(codex_app_server_protocol::AskForApproval::OnRequest),
                approvals_reviewer: Some(codex_app_server_protocol::ApprovalsReviewer::User),
                sandbox: Some(codex_app_server_protocol::SandboxMode::WorkspaceWrite),
                ..Default::default()
            })
            .await?;
        let thread: codex_app_server_protocol::ThreadStartResponse = app.read_response(id).await?;
        let id = app
            .send_request(
                "turn/start",
                Some(json!({
                    "threadId": thread.thread.id,
                    "input": [{"type": "text", "text": "Run the command"}],
                })),
            )
            .await?;
        let _: codex_app_server_protocol::TurnStartResponse = app.read_response(id).await?;
        let request = timeout(
            DEFAULT_READ_TIMEOUT,
            app.read_stream_until_request_message(),
        )
        .await??;
        assert!(matches!(
            request,
            ServerRequest::CommandExecutionRequestApproval { .. }
        ));
        let _: AccountUpdatedNotification = app.read_notification("account/updated").await?;
        let id = app
            .send_request(
                "accountSession/switch",
                Some(json!({
                    "sessionId": "another-session", "accountId": WORKSPACE_ID_SECOND_ALLOWED,
                })),
            )
            .await?;
        let error = app
            .read_stream_until_error_message(RequestId::Integer(id))
            .await?;
        assert!(
            error
                .error
                .message
                .contains("active managed account session")
        );
        let id = app
            .send_request("thread/loaded/list", Some(json!({})))
            .await?;
        let loaded: codex_app_server_protocol::ThreadLoadedListResponse =
            app.read_response(id).await?;
        assert_eq!(loaded.data, vec![thread.thread.id.clone()]);
        assert_eq!(load_file_auth(home.path())?, Some(original.clone()));
        Some(thread.thread.id)
    } else {
        None
    };
    let id = app
        .send_request(
            "accountSession/switch",
            Some(json!({
                "sessionId": session_id, "accountId": WORKSPACE_ID_SECOND_ALLOWED,
                "allowBrowserLogin": scenario == SwitchScenario::BrowserSignIn,
            })),
        )
        .await?;
    if scenario == SwitchScenario::BrowserSignIn {
        let response: codex_app_server_protocol::AccountSessionsSwitchResponse =
            app.read_response(id).await?;
        let codex_app_server_protocol::AccountSessionsSwitchResponse::BrowserLogin {
            login_id,
            auth_url,
        } = response
        else {
            bail!("expected browser SSO");
        };
        let url = url::Url::parse(&auth_url)?;
        let query: std::collections::HashMap<_, _> = url.query_pairs().collect();
        for (name, value) in [
            ("current_workspace_id", WORKSPACE_ID_SECOND_ALLOWED),
            ("allowed_workspace_id", WORKSPACE_ID_SECOND_ALLOWED),
            ("login_hint", "person@example.com"),
            ("connection", "test-enterprise"),
        ] {
            assert_eq!(query.get(name).map(AsRef::as_ref), Some(value));
        }
        assert!(!query.contains_key("prompt"));
        assert!(!query.contains_key("reauth"));
        let id = app
            .send_cancel_login_account_request(CancelLoginAccountParams { login_id })
            .await?;
        let _: CancelLoginAccountResponse = app.read_response(id).await?;
        assert_eq!(load_file_auth(home.path())?, Some(original));
        return Ok(());
    }
    if scenario != SwitchScenario::Success {
        let error = app
            .read_stream_until_error_message(RequestId::Integer(id))
            .await?;
        let expected = match scenario {
            SwitchScenario::PendingLogin => "current login",
            SwitchScenario::RequiresSignIn => "requires a new sign-in",
            SwitchScenario::GovernmentWorkspace => "government workspaces",
            _ => "Workspace validation failed",
        };
        assert!(error.error.message.contains(expected), "{error:?}");
        assert_eq!(load_file_auth(home.path())?, Some(original));
        if let Some(login_id) = login_id {
            let id = app
                .send_cancel_login_account_request(CancelLoginAccountParams { login_id })
                .await?;
            let cancelled: CancelLoginAccountResponse = app.read_response(id).await?;
            assert_eq!(cancelled.status, CancelLoginAccountStatus::Canceled);
        }
        return Ok(());
    }
    let thread_id = thread_id.expect("success scenario starts a thread");
    let closed = timeout(
        DEFAULT_READ_TIMEOUT,
        app.read_stream_until_notification_message("thread/closed"),
    )
    .await??;
    assert_eq!(
        closed.params.expect("thread/closed params")["threadId"],
        thread_id.as_str()
    );
    let interrupted: TurnCompletedNotification = app.read_notification("turn/completed").await?;
    assert_eq!(interrupted.turn.status, TurnStatus::Interrupted);
    let switched: AccountSessionsResponse =
        timeout(DEFAULT_READ_TIMEOUT, app.read_response(id)).await??;
    assert_eq!(
        switched.active_session_id.as_deref(),
        Some(session_id.as_str())
    );
    assert_eq!(
        switched.sessions[0]
            .selected_workspace_account_id
            .as_deref(),
        Some(WORKSPACE_ID_SECOND_ALLOWED)
    );
    let notification = timeout(
        DEFAULT_READ_TIMEOUT,
        app.read_stream_until_notification_message("account/updated"),
    )
    .await??;
    assert_eq!(
        serde_json::from_value::<AccountUpdatedNotification>(
            notification.params.expect("account/updated params")
        )?,
        AccountUpdatedNotification {
            reason: None,
            auth_mode: Some(AuthMode::Chatgpt),
            plan_type: Some(AccountPlanType::Business),
        }
    );
    assert_eq!(
        read_account(&mut app).await?.account,
        Some(Account::Chatgpt {
            email: Some("person@example.com".into()),
            workspace_name: None,
            plan_type: AccountPlanType::Business,
        })
    );
    let mut expected = original;
    let tokens = expected.tokens.as_mut().expect("managed tokens exist");
    tokens.account_id = Some(WORKSPACE_ID_SECOND_ALLOWED.into());
    tokens.access_token = access_token;
    assert_eq!(load_file_auth(home.path())?, Some(expected.clone()));
    let id = app
        .send_request("account/read", Some(json!({"refreshToken": true})))
        .await?;
    let account: GetAccountResponse = app.read_response(id).await?;
    assert_eq!(
        account.account,
        Some(Account::Chatgpt {
            email: Some("person@example.com".into()),
            workspace_name: None,
            plan_type: AccountPlanType::Business
        })
    );
    let refreshed = load_file_auth(home.path())?.expect("managed auth exists");
    expected
        .tokens
        .as_mut()
        .expect("managed tokens exist")
        .refresh_token = "rotated-refresh-token".into();
    expected.last_refresh = refreshed.last_refresh;
    assert_eq!(refreshed, expected);
    let id = app
        .send_thread_resume_request(codex_app_server_protocol::ThreadResumeParams {
            thread_id: thread_id.clone(),
            exclude_turns: true,
            ..Default::default()
        })
        .await?;
    let _: codex_app_server_protocol::ThreadResumeResponse = app.read_response(id).await?;
    let id = app
        .send_request(
            "accountSession/switch",
            Some(json!({"sessionId": session_id, "accountId": WORKSPACE_ID_SECOND_ALLOWED})),
        )
        .await?;
    let unchanged: AccountSessionsResponse = app.read_response(id).await?;
    assert_eq!(unchanged.active_session_id, Some(session_id));
    assert_eq!(
        unchanged.sessions[0]
            .selected_workspace_account_id
            .as_deref(),
        Some(WORKSPACE_ID_SECOND_ALLOWED)
    );
    let id = app
        .send_request("thread/loaded/list", Some(json!({})))
        .await?;
    let loaded: codex_app_server_protocol::ThreadLoadedListResponse = app.read_response(id).await?;
    assert_eq!(loaded.data, vec![thread_id]);
    let id = app
        .send_request(
            "turn/start",
            Some(json!({
                "threadId": loaded.data[0],
                "input": [{"type": "text", "text": "Continue in the selected workspace"}],
            })),
        )
        .await?;
    let _: codex_app_server_protocol::TurnStartResponse = app.read_response(id).await?;
    let completed: TurnCompletedNotification = timeout(
        DEFAULT_READ_TIMEOUT,
        app.read_notification("turn/completed"),
    )
    .await??;
    assert_eq!(completed.turn.status, TurnStatus::Completed);
    let requests = inference
        .expect("success scenario mounts inference")
        .requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[0].header("chatgpt-account-id"),
        Some(WORKSPACE_ID_INITIAL.into())
    );
    assert_eq!(
        requests[1].header("chatgpt-account-id"),
        Some(WORKSPACE_ID_SECOND_ALLOWED.into())
    );
    assert_eq!(requests[1].header("x-codex-turn-state"), None);
    Ok(())
}

#[tokio::test]
async fn account_session_list_is_empty_without_a_managed_chatgpt_login() -> Result<()> {
    let home = TempDir::new()?;
    let mut app = TestAppServer::builder()
        .with_codex_home(home.path())
        .with_env_overrides(&[("OPENAI_API_KEY", None)])
        .build_initialized()
        .await?;
    assert_single_login_only(&mut app, home.path()).await?;
    let id = app
        .send_login_account_api_key_request("test-api-key")
        .await?;
    let _: LoginAccountResponse = app.read_response(id).await?;
    assert_single_login_only(&mut app, home.path()).await?;

    let token = encode_id_token(
        &ChatGptIdTokenClaims::new()
            .chatgpt_user_id("external-user")
            .chatgpt_account_id(WORKSPACE_ID_INITIAL),
    )?;
    let id = app
        .send_chatgpt_auth_tokens_login_request(
            token,
            WORKSPACE_ID_INITIAL.to_owned(),
            Some("pro".to_string()),
        )
        .await?;
    assert_eq!(
        app.read_response::<LoginAccountResponse>(id).await?,
        LoginAccountResponse::ChatgptAuthTokens {}
    );
    assert_single_login_only(&mut app, home.path()).await?;
    Ok(())
}

pub(super) async fn assert_single_login_only(
    app: &mut TestAppServer,
    home: &std::path::Path,
) -> Result<()> {
    set_saved_accounts(app, /*enabled*/ true).await?;
    let response = list_sessions(app, /*refresh*/ true).await?;
    assert_eq!(
        response,
        AccountSessionsResponse {
            supports_chatgpt_account_switching: false,
            active_session_id: None,
            sessions: vec![]
        }
    );
    let before = load_file_auth(home)?;
    for (method, params) in [
        ("accountSession/add", json!({})),
        (
            "accountSession/switch",
            json!({"sessionId":"saved", "accountId": WORKSPACE_ID_INITIAL}),
        ),
    ] {
        let id = app.send_request(method, Some(params)).await?;
        let error = app
            .read_stream_until_error_message(RequestId::Integer(id))
            .await?;
        assert_eq!(
            error.error.code, -32600,
            "{method} must reject unsupported authentication"
        );
    }
    assert_eq!(load_file_auth(home)?, before);
    Ok(())
}

#[tokio::test]
#[serial(login_port)]
async fn saved_logins_sharing_a_workspace_remain_distinct() -> Result<()> {
    let home = TempDir::new()?;
    let backend = MockServer::start().await;
    write_chatgpt_auth(
        home.path(),
        ChatGptAuthFixture::new("user-first")
            .plan_type("plus")
            .chatgpt_user_id("user-first")
            .chatgpt_account_id(WORKSPACE_ID_INITIAL)
            .account_id(WORKSPACE_ID_INITIAL),
        AuthCredentialsStoreMode::File,
    )?;
    let initial_bytes = std::fs::read(home.path().join("auth.json"))?;
    let primary_auth = load_file_auth(home.path())?.context("initial primary credentials")?;
    let secondary_token = encode_id_token(
        &ChatGptIdTokenClaims::new()
            .email("other@example.test")
            .plan_type("plus")
            .chatgpt_user_id("user-second")
            .chatgpt_account_id(WORKSPACE_ID_INITIAL),
    )?;
    Mock::given(method("POST")).and(path("/oauth/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id_token": secondary_token, "access_token": secondary_token, "refresh_token": "second-refresh"
        }))).mount(&backend).await;
    create_config_toml(
        home.path(),
        CreateConfigTomlParams {
            requires_openai_auth: Some(true),
            base_url: Some(format!("{}/v1", backend.uri())),
            chatgpt_base_url: Some(format!("{}/backend-api", backend.uri())),
            ..Default::default()
        },
    )?;
    write_models_cache(home.path()).await?;
    let business_switching = Arc::new(AtomicBool::new(false));
    let membership_setting = Arc::clone(&business_switching);
    Mock::given(path("/backend-api/wham/accounts/check"))
        .respond_with(move |_: &wiremock::Request| {
            ResponseTemplate::new(200).set_body_json(json!({
                "accounts": [{
                    "id": WORKSPACE_ID_INITIAL,
                    "name": "Shared team",
                    "workspace_backend_origin": "https://chatgpt.com",
                    "account_routing_override": "NO_CONSTRAINT",
                    "structure": "workspace",
                    "plan_type": "team",
                    "enable_account_switching": false,
                    "self_serve_business_account_switching_enabled": membership_setting.load(Ordering::Relaxed)
                }],
                "account_ordering": [WORKSPACE_ID_INITIAL]
            }))
        })
        .mount(&backend)
        .await;
    Mock::given(path("/backend-api/wham/settings/user"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"commit_attribution_enabled":false})),
        )
        .mount(&backend)
        .await;
    Mock::given(path("/backend-api/wham/config/bundle"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .mount(&backend)
        .await;
    Mock::given(path("/oauth/revoke"))
        .and(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&backend)
        .await;
    let revoke = format!("{}/oauth/revoke", backend.uri());
    let issuer = backend.uri();
    let mut app = TestAppServer::builder()
        .with_codex_home(home.path())
        .with_env_overrides(&[
            ("OPENAI_API_KEY", None),
            ("CODEX_APP_SERVER_LOGIN_ISSUER", Some(issuer.as_str())),
            (
                codex_login::REVOKE_TOKEN_URL_OVERRIDE_ENV_VAR,
                Some(revoke.as_str()),
            ),
        ])
        .build_initialized()
        .await?;
    // A disabled switcher can still list the active login while storage is unavailable.
    let auth_path = home.path().join("auth.json");
    let backup = home.path().join("auth.backup");
    std::fs::rename(&auth_path, &backup)?;
    let active = list_sessions(&mut app, /*refresh*/ false).await?;
    assert_eq!(active.sessions[0].user_id.as_deref(), Some("user-first"));
    std::fs::rename(&backup, &auth_path)?;
    set_saved_accounts(&mut app, /*enabled*/ true).await?;
    // A self-serve Business owner can block Add without changing the active credentials.
    let blocked = app
        .send_request("accountSession/add", Some(json!({})))
        .await?;
    let error = app
        .read_stream_until_error_message(RequestId::Integer(blocked))
        .await?;
    assert_eq!(
        error.error.message,
        "Your workspace does not allow adding or switching accounts"
    );
    assert_eq!(load_file_auth(home.path())?, Some(primary_auth.clone()));
    business_switching.store(true, Ordering::Relaxed);

    // Start cancellation only after the new user's membership request is outstanding.
    let requested = Arc::new(tokio::sync::Notify::new());
    let signal = Arc::clone(&requested);
    Mock::given(path("/backend-api/wham/accounts/check"))
        .and(wiremock::matchers::header("authorization", format!("Bearer {secondary_token}").as_str()))
        .respond_with(move |_: &wiremock::Request| {
            signal.notify_one();
            ResponseTemplate::new(200).set_body_json(json!({
                "accounts": [{"id": WORKSPACE_ID_INITIAL,"workspace_backend_origin":"https://chatgpt.com","account_routing_override":"NO_CONSTRAINT","structure":"workspace","plan_type":"team"}],
                "account_ordering": [WORKSPACE_ID_INITIAL]
            })).set_delay(std::time::Duration::from_secs(10))
        })
        .with_priority(1)
        .up_to_n_times(1)
        .mount(&backend).await;
    let (pending, client) = start_add(&mut app).await?;
    let callback = saved_account_callback(&pending, "code", "secondary-code")?;
    let cancel_url = callback.join("/cancel")?;
    let callback_client = client.clone();
    let cancelled_callback =
        tokio::spawn(async move { callback_client.get(callback).send().await });
    tokio::time::timeout(std::time::Duration::from_secs(5), requested.notified()).await?;
    let response = client.get(cancel_url).send().await?;
    assert_eq!(response.status(), 200);
    assert_eq!(response.text().await?, "Cancellation requested");
    let cancelled: AccountLoginCompletedNotification =
        app.read_notification("account/login/completed").await?;
    assert!(!cancelled.success);

    let response =
        tokio::time::timeout(std::time::Duration::from_secs(3), cancelled_callback).await??;
    assert!(!response.is_ok_and(|response| response.status().is_redirection()));
    assert_eq!(load_file_auth(home.path())?, Some(primary_auth.clone()));
    let unchanged = list_sessions(&mut app, /*refresh*/ false).await?;
    assert_eq!(unchanged.sessions.len(), 1);
    assert_eq!(unchanged.sessions[0].user_id.as_deref(), Some("user-first"));

    let (declined, client) = start_add(&mut app).await?;
    let callback = saved_account_callback(&declined, "error", "access_denied")?;
    let response = client.get(callback).send().await?;
    assert_eq!(response.status(), 200);
    let completed: AccountLoginCompletedNotification =
        app.read_notification("account/login/completed").await?;
    assert_eq!(
        completed,
        AccountLoginCompletedNotification {
            login_id: Some(declined.login_id),
            success: false,
            error: Some("Login server error: Sign-in failed: access_denied".into()),
            onboarding_entrypoint: None,
        }
    );
    assert_eq!(list_sessions(&mut app, /*refresh*/ false).await?, unchanged);
    assert_eq!(load_file_auth(home.path())?, Some(primary_auth.clone()));

    // A rejected secondary bearer must not replace the original saved credentials.
    Mock::given(path("/backend-api/wham/accounts/check"))
        .and(wiremock::matchers::header(
            "authorization",
            format!("Bearer {secondary_token}").as_str(),
        ))
        .respond_with(ResponseTemplate::new(401))
        .with_priority(1)
        .up_to_n_times(1)
        .expect(1)
        .mount(&backend)
        .await;
    let (rejected, client) = start_add(&mut app).await?;
    client
        .get(saved_account_callback(&rejected, "code", "secondary-code")?)
        .send()
        .await?;
    let completed: AccountLoginCompletedNotification =
        app.read_notification("account/login/completed").await?;
    assert_eq!(completed.login_id, Some(rejected.login_id));
    assert!(!completed.success);
    assert_eq!(
        completed.error.as_deref(),
        Some("Login server error: Sign-in completed but credentials could not be saved locally.")
    );
    assert_eq!(list_sessions(&mut app, /*refresh*/ false).await?, unchanged);
    assert_eq!(std::fs::read(home.path().join("auth.json"))?, initial_bytes);

    let (pending, client) = start_add(&mut app).await?;
    let callback = saved_account_callback(&pending, "code", "secondary-code")?;
    // A browser following the previous listener's redirect cannot complete this login.
    let stale = client.get(callback.join("/success")?).send().await?;
    assert_eq!(stale.status(), 409);
    let redirect = client.get(callback).send().await?;
    assert_eq!(redirect.status(), 302);
    {
        // The inactive grant is committed before /success, with the root credential unchanged.
        assert_eq!(load_file_auth(home.path())?, Some(primary_auth));
        let finish = Url::parse(redirect.headers()["location"].to_str()?)?;
        let response = client.get(finish.join("/cancel")?).send().await?;
        assert_eq!(response.status(), 200);
        assert_eq!(response.text().await?, "Cancellation requested");
    }
    let completed: AccountLoginCompletedNotification =
        app.read_notification("account/login/completed").await?;
    assert_eq!(completed.login_id, Some(pending.login_id));
    assert!(completed.success, "{:?}", completed.error);
    let cancel = app
        .send_request(
            "account/login/cancel",
            Some(json!({"loginId": completed.login_id})),
        )
        .await?;
    let _: CancelLoginAccountResponse = app.read_response(cancel).await?;
    let listing = list_sessions(&mut app, /*refresh*/ true).await?;
    assert!(!listing.supports_chatgpt_account_switching);
    assert_eq!(listing.sessions.len(), 2);
    let session = |user| {
        listing
            .sessions
            .iter()
            .find(|login| login.user_id.as_deref() == Some(user))
    };
    let first = &session("user-first")
        .context("first saved login")?
        .session_id;
    let second = &session("user-second")
        .context("second saved login")?
        .session_id;
    assert_eq!(listing.active_session_id.as_ref(), Some(first));
    let id = app
        .send_request("accountSession/add", Some(json!({})))
        .await?;
    let error = app
        .read_stream_until_error_message(RequestId::Integer(id))
        .await?;
    assert!(error.error.message.contains("two accounts"));
    let id = app
        .send_request(
            "accountSession/switch",
            Some(json!({"sessionId":second, "accountId":WORKSPACE_ID_INITIAL})),
        )
        .await?;
    let error = app
        .read_stream_until_error_message(RequestId::Integer(id))
        .await?;
    assert_eq!(error.error.code, -32600);
    Ok(())
}

async fn start_add(
    app: &mut TestAppServer,
) -> Result<(AccountSessionsAddResponse, codex_http_client::HttpClient)> {
    let id = app
        .send_request("accountSession/add", Some(json!({})))
        .await?;
    // Each attempt replaces the listener on the same port. Never reuse its predecessor's connection.
    let client = HttpClientBuilder::new()
        .without_redirects()
        .build_direct()?;
    Ok((app.read_response(id).await?, client))
}

pub(super) async fn list_sessions(
    app: &mut TestAppServer,
    refresh: bool,
) -> Result<AccountSessionsResponse> {
    let id = app
        .send_request(
            "accountSession/list",
            Some(json!({"refreshWorkspaceMetadata":refresh})),
        )
        .await?;
    app.read_response(id).await
}

async fn set_saved_accounts(app: &mut TestAppServer, enabled: bool) -> Result<()> {
    let id = app
        .send_request(
            "experimentalFeature/enablement/set",
            Some(json!({"enablement":{"chatgpt_account_switching":enabled}})),
        )
        .await?;
    let result: serde_json::Value = app.read_response(id).await?;
    assert_eq!(result["enablement"]["chatgpt_account_switching"], enabled);
    Ok(())
}

fn saved_account_callback(
    pending: &AccountSessionsAddResponse,
    key: &str,
    value: &str,
) -> Result<Url> {
    let authorize = Url::parse(&pending.auth_url)?;
    let query: std::collections::HashMap<_, _> = authorize.query_pairs().collect();
    let mut callback = Url::parse(query.get("redirect_uri").context("redirect URI")?)?;
    callback
        .query_pairs_mut()
        .append_pair(key, value)
        .append_pair("state", query.get("state").context("OAuth state")?);
    Ok(callback)
}
