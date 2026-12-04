//! Covers OAuth recovery and authentication challenges in running MCP connections.

use super::EnvVarGuard;
use super::OAuthCredentialExpiry;
use super::read_only_user_turn;
use super::write_fallback_oauth_tokens;
use std::sync::Arc;

use codex_config::DEFAULT_MCP_SERVER_ENVIRONMENT_ID;
use codex_config::McpServerConfig;
use codex_config::types::AuthKeyringBackendKind;
use codex_config::types::OAuthCredentialsStoreMode;
use codex_core::ConfigRefreshOutcome;
use codex_features::Feature;
use codex_protocol::items::McpToolCallStatus;
use codex_protocol::items::TurnItem;
use codex_protocol::mcp::CallToolResult;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::McpStartupFailureReason;
use codex_protocol::protocol::McpStartupStatus;
use codex_rmcp_client::stored_oauth_credentials;
use core_test_support::apps_test_server::AppsTestServer;
use core_test_support::responses;
use core_test_support::skip_if_no_network;
use core_test_support::test_codex::test_codex;
use core_test_support::wait_for_event;
use core_test_support::wait_for_mcp_server;
use pretty_assertions::assert_eq;
use serde_json::json;
use serial_test::serial;
use test_case::test_case;
use wiremock::Mock;
use wiremock::ResponseTemplate;
use wiremock::matchers::body_partial_json;
use wiremock::matchers::body_string_contains;
use wiremock::matchers::method;
use wiremock::matchers::path;

enum ConfigRefreshPath {
    Runtime,
    Mcp,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial(codex_home)]
async fn rejected_refresh_requires_reauthentication_after_runtime_rebuild() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));

    let responses_server = responses::start_mock_server().await;
    let mcp_server = responses::start_mock_server().await;
    let http_server = AppsTestServer::mount(&mcp_server).await?;
    let server_name = "rejected_refresh";
    let server_url = format!("{}/api/codex/ps/mcp", http_server.chatgpt_base_url);
    Mock::given(method("GET"))
        .and(path(
            "/.well-known/oauth-authorization-server/api/codex/ps/mcp",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "issuer": server_url,
            "authorization_endpoint": format!("{}/oauth/authorize", mcp_server.uri()),
            "token_endpoint": format!("{}/oauth/token", mcp_server.uri()),
        })))
        .mount(&mcp_server)
        .await;
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .and(body_string_contains(
            "refresh_token=synthetic-refresh-token",
        ))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({"error": "invalid_grant"})))
        .expect(1)
        .mount(&mcp_server)
        .await;
    let server_config: McpServerConfig = serde_json::from_value(json!({
        "url": server_url,
        "environment_id": DEFAULT_MCP_SERVER_ENVIRONMENT_ID,
    }))?;
    let credential_name = server_config.oauth_credential_name(server_name);
    let home = Arc::new(tempfile::tempdir()?);
    let _codex_home_guard = EnvVarGuard::set("CODEX_HOME", home.path().as_os_str());
    write_fallback_oauth_tokens(
        credential_name.as_ref(),
        &server_url,
        "test-client-id",
        "synthetic-access-token",
        "synthetic-refresh-token",
        OAuthCredentialExpiry::Expired,
    )
    .await?;
    // Another binary may have saved the same credential under a different computed key.
    let credentials_path = home.path().join(".credentials.json");
    let saved: serde_json::Map<String, serde_json::Value> =
        serde_json::from_slice(&std::fs::read(&credentials_path)?)?;
    let entry = saved.into_values().next().expect("seeded file entry");
    std::fs::write(
        &credentials_path,
        serde_json::to_vec(&json!({"!legacy-key": entry}))?,
    )?;
    let mut expected = stored_oauth_credentials(
        credential_name.as_ref(),
        &server_url,
        OAuthCredentialsStoreMode::File,
        AuthKeyringBackendKind::default(),
    )?
    .expect("seeded credentials");
    expected.token_response.0.set_refresh_token(None);

    // Rebuilding the agent must observe durable retirement, not retry the rejected token.
    for _ in 0..2 {
        let server_config = server_config.clone();
        let fixture = test_codex()
            .with_home(Arc::clone(&home))
            .with_config(move |config| {
                config
                    .features
                    .enable(Feature::McpOAuthRefreshCoordination)
                    .expect("test config should allow coordinated OAuth refresh");
                config.mcp_oauth_credentials_store_mode = OAuthCredentialsStoreMode::File;
                config
                    .mcp_servers
                    .set([(server_name.to_string(), server_config)].into())
                    .expect("test config should allow the OAuth server");
            })
            // The OAuth provider stays on the host when the executor is remote.
            .build_with_remote_and_local_env(&responses_server)
            .await?;
        let mut failures = Vec::new();
        wait_for_event(&fixture.codex, |event| {
            if let EventMsg::McpStartupUpdate(update) = event
                && update.server == server_name
                && let McpStartupStatus::Failed { reason, .. } = &update.status
            {
                failures.push(*reason);
            }
            matches!(event, EventMsg::McpStartupComplete(_))
        })
        .await;
        assert_eq!(
            failures,
            vec![Some(McpStartupFailureReason::ReauthenticationRequired)]
        );
        assert_eq!(
            stored_oauth_credentials(
                credential_name.as_ref(),
                &server_url,
                OAuthCredentialsStoreMode::File,
                AuthKeyringBackendKind::default(),
            )?,
            Some(expected.clone()),
        );
        fixture.codex.shutdown_and_wait().await?;
    }
    mcp_server.verify().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_auth_challenge_reaches_agent_tool_call_events_without_replay() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));

    let responses_server = responses::start_mock_server().await;
    let mcp_server = responses::start_mock_server().await;
    let http_server = AppsTestServer::mount(&mcp_server).await?;
    let challenge = r#"Bearer error="invalid_token", scope="calendar:read", resource_metadata="https://example.com/.well-known/oauth-protected-resource""#;
    Mock::given(method("POST"))
        .and(path("/api/codex/ps/mcp"))
        .and(body_partial_json(json!({"method": "tools/call"})))
        .respond_with(
            ResponseTemplate::new(/*s*/ 401)
                .append_header("www-authenticate", r#"Basic realm="proxy, login""#)
                .append_header("www-authenticate", challenge),
        )
        .with_priority(/*p*/ 1)
        .expect(1)
        .mount(&mcp_server)
        .await;
    let call_id = "auth-challenge-call";
    let model_requests = responses::mount_sse_sequence(
        &responses_server,
        vec![
            responses::sse(vec![
                responses::ev_response_created("resp-1"),
                responses::ev_function_call_with_namespace(
                    call_id,
                    "mcp__reauth",
                    "calendar_list_events",
                    "{}",
                ),
                responses::ev_completed("resp-1"),
            ]),
            responses::sse(vec![
                responses::ev_response_created("resp-2"),
                responses::ev_assistant_message("msg-1", "Please reconnect the MCP server."),
                responses::ev_completed("resp-2"),
            ]),
        ],
    )
    .await;
    let server_config: McpServerConfig = serde_json::from_value(json!({
        "url": format!("{}/api/codex/ps/mcp", http_server.chatgpt_base_url),
        "environment_id": DEFAULT_MCP_SERVER_ENVIRONMENT_ID,
    }))?;
    let fixture = test_codex()
        .with_config(move |config| {
            config
                .mcp_servers
                .set([("reauth".to_string(), server_config)].into())
                .expect("test config should allow the MCP server");
        })
        // The mock MCP endpoint stays on the host when the executor is remote.
        .build_with_remote_and_local_env(&responses_server)
        .await?;
    wait_for_mcp_server(&fixture.codex, "reauth").await?;
    fixture
        .codex
        .start_or_steer_turn(read_only_user_turn(&fixture, "List calendar events."))
        .await?;

    let mut end_results = Vec::new();
    let mut completed_results = Vec::new();
    wait_for_event(&fixture.codex, |event| {
        match event {
            EventMsg::McpToolCallEnd(event) if event.call_id == call_id => {
                end_results.push(event.result.clone());
            }
            EventMsg::ItemCompleted(event) => {
                if let TurnItem::McpToolCall(item) = &event.item
                    && item.id == call_id
                {
                    completed_results.push((item.status, item.result.clone(), item.error.clone()));
                }
            }
            _ => {}
        }
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;

    let expected = CallToolResult {
        content: vec![json!({"type": "text", "text": "Authentication required"})],
        structured_content: None,
        is_error: Some(true),
        meta: Some(json!({
            "mcp/www_authenticate": [format!(r#"Basic realm="proxy, login", {challenge}"#)],
        })),
    };
    assert_eq!(end_results, vec![Ok(expected.clone())]);
    assert_eq!(
        completed_results,
        vec![(McpToolCallStatus::Failed, Some(expected), None)]
    );
    assert_eq!(model_requests.requests().len(), 2);
    mcp_server.verify().await;
    fixture.codex.shutdown_and_wait().await?;
    Ok(())
}

#[test_case(ConfigRefreshPath::Runtime; "runtime configuration refresh")]
#[test_case(ConfigRefreshPath::Mcp; "MCP configuration refresh")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial(codex_home)]
async fn oauth_mode_refresh_replaces_the_live_connection(
    refresh_path: ConfigRefreshPath,
) -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));

    let responses_server = responses::start_mock_server().await;
    let mcp_server = responses::start_mock_server().await;
    let (http_server, startup_control) =
        AppsTestServer::mount_with_startup_control(&mcp_server).await?;
    let server_name = "oauth_refresh";
    let server_url = format!("{}/api/codex/ps/mcp", http_server.chatgpt_base_url);
    Mock::given(method("GET"))
        .and(path(
            "/.well-known/oauth-authorization-server/api/codex/ps/mcp",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "issuer": server_url,
            "authorization_endpoint": format!("{}/oauth/authorize", mcp_server.uri()),
            "token_endpoint": format!("{}/oauth/token", mcp_server.uri()),
        })))
        .mount(&mcp_server)
        .await;
    let server_config: McpServerConfig = serde_json::from_value(json!({
        "url": server_url,
        "environment_id": DEFAULT_MCP_SERVER_ENVIRONMENT_ID,
    }))?;
    let home = Arc::new(tempfile::tempdir()?);
    let _codex_home_guard = EnvVarGuard::set("CODEX_HOME", home.path().as_os_str());
    write_fallback_oauth_tokens(
        server_config.oauth_credential_name(server_name).as_ref(),
        &server_url,
        "test-client-id",
        "synthetic-access-token",
        "synthetic-refresh-token",
        OAuthCredentialExpiry::Valid,
    )
    .await?;
    let fixture = test_codex()
        .with_home(home)
        .with_config(move |config| {
            config
                .features
                .disable(Feature::McpOAuthRefreshCoordination)
                .expect("test config should allow the OAuth coordination feature");
            config.mcp_oauth_credentials_store_mode = OAuthCredentialsStoreMode::File;
            config
                .mcp_servers
                .set([(server_name.to_string(), server_config)].into())
                .expect("test config should allow the OAuth server");
        })
        // The mock MCP endpoint is on the host, including when the executor is remote.
        .build_with_remote_and_local_env(&responses_server)
        .await?;

    let initial_result = fixture
        .codex
        .call_mcp_tool(
            server_name,
            /*environment_id*/ None,
            "calendar_list_events",
            /*arguments*/ None,
            /*meta*/ None,
        )
        .await?;
    assert_eq!(startup_control.initialize_attempts(), 1);

    for (enabled, expected_initializations) in [(true, 2), (true, 2), (false, 3)] {
        let current_config = fixture.codex.config().await;
        let mut refreshed_config = fixture.config.clone();
        refreshed_config
            .features
            .set_enabled(Feature::McpOAuthRefreshCoordination, enabled)?;
        match refresh_path {
            ConfigRefreshPath::Runtime => {
                let _ = fixture
                    .codex
                    .refresh_runtime_config(current_config, refreshed_config)
                    .await;
            }
            ConfigRefreshPath::Mcp => {
                let _ = fixture
                    .codex
                    .refresh_mcp_config(current_config, refreshed_config)
                    .await;
            }
        }
        // A normal tool call reconciles the refreshed config without forcing a reconnect.
        let result = fixture
            .codex
            .call_mcp_tool(
                server_name,
                /*environment_id*/ None,
                "calendar_list_events",
                /*arguments*/ None,
                /*meta*/ None,
            )
            .await?;
        assert_eq!(result, initial_result);
        assert_eq!(
            startup_control.initialize_attempts(),
            expected_initializations
        );
    }

    fixture.codex.shutdown_and_wait().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disabled_oauth_store_uses_host_headers_on_connect_and_reconnect() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));
    // The credential store resolves CODEX_HOME from the process, independently of the fixture.
    const CHILD: &str = "CODEX_TEST_DISABLED_MCP_OAUTH_STORE";
    if std::env::var_os(CHILD).is_none() {
        let home = tempfile::tempdir()?;
        let status = tokio::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "suite::rmcp_client::oauth_refresh_tests::disabled_oauth_store_uses_host_headers_on_connect_and_reconnect",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("CODEX_HOME", home.path())
            .status()
            .await?;
        assert!(
            status.success(),
            "disabled OAuth store child failed: {status}"
        );
        assert!(home.path().join(".credentials.json").is_file());
        return Ok(());
    }

    let responses_server = responses::start_mock_server().await;
    let mcp_server = responses::start_mock_server().await;
    let http_server = AppsTestServer::mount(&mcp_server).await?;
    let server_url = format!("{}/api/codex/ps/mcp", http_server.chatgpt_base_url);
    let server_name = "host_authenticated";
    // A standard Authorization header already bypasses the stored-token lookup.
    let server_with_header = |value: &str| -> serde_json::Result<McpServerConfig> {
        serde_json::from_value(json!({
            "url": server_url,
            "environment_id": DEFAULT_MCP_SERVER_ENVIRONMENT_ID,
            "http_headers": { "X-Test-Host-Auth": value },
        }))
    };
    let initial = server_with_header("initial")?;
    let refreshed = server_with_header("refreshed")?;
    let home = std::path::PathBuf::from(std::env::var_os("CODEX_HOME").unwrap());
    assert!(!home.join(".credentials.json").try_exists()?);
    let locks = home.join("mcp-oauth-locks");
    assert!(!locks.try_exists()?);
    let credential_name = initial.oauth_credential_name(server_name);
    assert_eq!(
        credential_name,
        refreshed.oauth_credential_name(server_name)
    );
    write_fallback_oauth_tokens(
        credential_name.as_ref(),
        &server_url,
        "test-client-id",
        "shared-access-token",
        "shared-refresh-token",
        OAuthCredentialExpiry::Valid,
    )
    .await?;
    // Remove locks created by the seed write so even a subsequent lookup miss is observable.
    std::fs::remove_dir_all(&locks)?;

    let fixture = test_codex()
        .with_config(move |config| {
            config.mcp_oauth_credentials_store_mode = OAuthCredentialsStoreMode::Disabled;
            config
                .mcp_servers
                .set([(server_name.to_string(), initial)].into())
                .expect("test config should allow the MCP server");
        })
        .build_with_remote_and_local_env(&responses_server)
        .await?;
    wait_for_mcp_server(&fixture.codex, server_name).await?;

    let current = fixture.codex.config().await;
    let mut config = fixture.config.clone();
    config
        .mcp_servers
        .set([(server_name.to_string(), refreshed)].into())?;
    assert_eq!(
        fixture.codex.refresh_mcp_config(current, config).await,
        ConfigRefreshOutcome::Published
    );
    fixture
        .codex
        .call_mcp_tool(
            server_name,
            /*environment_id*/ None,
            "calendar_list_events",
            /*arguments*/ None,
            /*meta*/ None,
        )
        .await?;
    fixture.codex.shutdown_and_wait().await?;

    let requests = mcp_server.received_requests().await.unwrap();
    let mut handshakes = Vec::new();
    for request in &requests {
        assert!(!request.headers.contains_key("authorization"));
        if let Ok(body) = serde_json::from_slice::<serde_json::Value>(&request.body)
            && body["method"] == "initialize"
        {
            handshakes.push(request.headers["x-test-host-auth"].to_str()?);
        }
    }
    assert_eq!(handshakes, ["initial", "refreshed"]);
    assert!(!locks.try_exists()?);
    Ok(())
}
