//! Gateway OAuth RPCs expose login progress, cancellation, and initialization policy.

use anyhow::Context;
use anyhow::Result;
use app_test_support::TestAppServer;
use codex_app_server_protocol::ClientInfo;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::GatewayOAuthCancelResponse;
use codex_app_server_protocol::GatewayOAuthChangedNotification;
use codex_app_server_protocol::GatewayOAuthLoginResponse;
use codex_app_server_protocol::GatewayOAuthReadResponse;
use codex_app_server_protocol::GatewayOAuthStatus;
use codex_app_server_protocol::InitializeCapabilities;
use codex_app_server_protocol::JSONRPCErrorError;
use codex_app_server_protocol::LogoutAccountResponse;
use codex_app_server_protocol::RequestId;
use codex_app_server_protocol::ThreadStartParams;
use codex_app_server_protocol::ThreadStartResponse;
use codex_app_server_protocol::TurnCompletedNotification;
use codex_app_server_protocol::TurnStartParams;
use codex_app_server_protocol::TurnStartResponse;
use codex_app_server_protocol::TurnStatus;
use codex_app_server_protocol::UserInput;
use core_test_support::oauth::mount_device_code_grant;
use core_test_support::responses;
use pretty_assertions::assert_eq;
use std::time::Duration;
use tempfile::TempDir;
use tokio::time::timeout;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::ResponseTemplate;
use wiremock::matchers::body_string_contains;
use wiremock::matchers::header;
use wiremock::matchers::method;
use wiremock::matchers::path;

fn gateway_config(oauth: &MockServer) -> String {
    format!(
        r#"
model_provider = "gateway"
[features]
secret_auth_storage = true
[model_providers.gateway]
name = "Test gateway"
base_url = "{url}/v1"
wire_api = "responses"
[model_providers.gateway.gateway_oauth]
authorization_url = "{url}/authorize"
token_url = "{url}/token"
client_id = "app-server-explicit-test"
delivery = {{ kind = "header", name = "X-Gateway-Authorization" }}
"#,
        url = oauth.uri()
    )
}

async fn gateway_server(home: &std::path::Path) -> Result<TestAppServer> {
    let mut server = TestAppServer::builder()
        .with_codex_home(home)
        .with_env_overrides(app_test_support::CLEARED_OPENAI_AUTH_ENV)
        .build()
        .await?;
    server
        .initialize_with_capabilities(
            ClientInfo {
                name: "gateway-test".to_string(),
                title: None,
                version: "1".to_string(),
            },
            Some(InitializeCapabilities {
                explicit_gateway_oauth: true,
                experimental_api: true,
                ..Default::default()
            }),
        )
        .await?;
    Ok(server)
}

async fn read_gateway(server: &mut TestAppServer) -> Result<GatewayOAuthReadResponse> {
    server
        .request(|id| ClientRequest::GatewayOAuthRead {
            request_id: id,
            params: None,
        })
        .await
}

async fn cancel_gateway(server: &mut TestAppServer) -> Result<GatewayOAuthCancelResponse> {
    server
        .request(|id| ClientRequest::GatewayOAuthCancel {
            request_id: id,
            params: None,
        })
        .await
}

async fn gateway_login_prompt(server: &mut TestAppServer) -> Result<url::Url> {
    timeout(TIMEOUT, async {
        loop {
            let changed: GatewayOAuthChangedNotification = server
                .read_notification("account/gatewayOAuth/changed")
                .await?;
            if let Some(url) = changed.auth_url {
                return Ok(url::Url::parse(&url)?);
            }
        }
    })
    .await?
}

const TIMEOUT: Duration = Duration::from_secs(/*secs*/ 30);

#[tokio::test]
async fn model_list_requests_restart_after_gateway_provider_changes() -> Result<()> {
    let oauth = MockServer::start().await;
    let original = gateway_config(&oauth);
    for replacement in [
        String::new(), // Switch to the default provider without gateway OAuth.
        original.replace("/authorize", "/replacement-authorize"),
    ] {
        let home = TempDir::new()?;
        let config_path = home.path().join("config.toml");
        std::fs::write(&config_path, &original)?;
        let mut server = gateway_server(home.path()).await?;
        std::fs::write(&config_path, replacement)?;
        let models = server
            .send_raw_request("model/list", Some(serde_json::json!({})))
            .await?;
        let error = timeout(
            TIMEOUT,
            server.read_stream_until_error_message(RequestId::Integer(models)),
        )
        .await??;
        assert_eq!(error.error, JSONRPCErrorError {
            code: -32600,
            message: "Model provider settings changed. Restart Codex to apply them, then retry fetching the model list".to_string(),
            data: None,
        });
    }
    Ok(())
}

#[tokio::test]
async fn working_gateway_exporter_allows_model_list_without_an_oauth_session() -> Result<()> {
    let oauth = MockServer::start().await;
    let home = TempDir::new()?;
    let token_file = home.path().join("exported-token");
    std::fs::write(&token_file, "")?;
    let file_arg = serde_json::to_string(&token_file)?;
    let command = if cfg!(windows) {
        format!("command = 'cmd.exe', args = ['/D', '/C', 'type', {file_arg}]")
    } else {
        format!("command = 'cat', args = [{file_arg}]")
    };
    std::fs::write(
        home.path().join("config.toml"),
        format!(
            r#"
model_provider = "gateway"
[model_providers.gateway]
name = "Test gateway"
base_url = "{url}/v1"
[model_providers.gateway.gateway_oauth]
credential_export = {{ {command} }}
"#,
            url = oauth.uri()
        ),
    )?;
    let mut server = gateway_server(home.path()).await?;
    let response = read_gateway(&mut server).await?;
    assert!(!response.required);
    assert_eq!(response.status, None);
    // A local list still requires credentials, even when no remote catalog is fetched.
    let id = server
        .send_raw_request("model/list", Some(serde_json::json!({})))
        .await?;
    let error = server
        .read_stream_until_error_message(RequestId::Integer(id))
        .await?;
    assert!(
        error
            .error
            .message
            .contains("Gateway credential export must print one access token")
    );
    std::fs::write(&token_file, "exported")?;
    for _ in 0..2 {
        let _: codex_app_server_protocol::ModelListResponse = server
            .request(|request_id| ClientRequest::ModelList {
                request_id,
                params: codex_app_server_protocol::ModelListParams::default(),
            })
            .await?;
        // The next preflight can use the token cached by the first.
        std::fs::write(&token_file, "")?;
    }
    assert!(
        oauth
            .received_requests()
            .await
            .unwrap()
            .iter()
            .all(|request| !matches!(request.url.path(), "/authorize" | "/token"))
    );
    Ok(())
}

/// Account changes reload the catalog before validating a retained OAuth gateway.
#[tokio::test]
async fn model_list_leaves_oauth_gateway_after_account_change() -> Result<()> {
    let oauth = MockServer::start().await;
    let home = TempDir::new()?;
    std::fs::write(home.path().join("config.toml"), gateway_config(&oauth))?;
    let mut server = gateway_server(home.path()).await?;
    std::fs::write(home.path().join("config.toml"), "")?;
    std::fs::write(
        home.path().join("requirements.toml"),
        "model_provider = 'openai'",
    )?;
    let id = server
        .send_login_account_api_key_request("sk-catalog-test")
        .await?;
    let _: codex_app_server_protocol::LoginAccountResponse = server.read_response(id).await?;
    server
        .read_stream_until_notification_message("account/updated")
        .await?;
    let models: codex_app_server_protocol::ModelListResponse = server
        .request(|request_id| ClientRequest::ModelList {
            request_id,
            params: codex_app_server_protocol::ModelListParams::default(),
        })
        .await?;
    assert!(!models.data.is_empty());
    assert!(
        oauth
            .received_requests()
            .await
            .expect("gateway requests")
            .is_empty()
    );
    Ok(())
}

async fn login_to_gateway(server: &mut TestAppServer, oauth: &MockServer) -> Result<()> {
    Mock::given(method("POST"))
        .and(path("/token"))
        .and(body_string_contains("grant_type=authorization_code"))
        .respond_with(ResponseTemplate::new(/*s*/ 200).set_body_json(serde_json::json!({
            "access_token": "gateway-access", "refresh_token": "gateway-refresh", "expires_in": 3600,
        })))
        .expect(/*r*/ 1)
        .mount(oauth)
        .await;
    let login = server
        .send_raw_request("account/gatewayOAuth/login", /*params*/ None)
        .await?;
    complete_browser_sign_in(gateway_login_prompt(server).await?).await?;
    let _: GatewayOAuthLoginResponse = server.read_response(login).await?;
    Ok(())
}

async fn complete_browser_sign_in(url: url::Url) -> Result<()> {
    let query = url
        .query_pairs()
        .collect::<std::collections::HashMap<_, _>>();
    let mut callback = url::Url::parse(query.get("redirect_uri").context("callback URI")?)?;
    callback
        .query_pairs_mut()
        .append_pair("code", "accepted")
        .append_pair("state", query.get("state").context("OAuth state")?);
    codex_login::default_client::create_client_without_request_logging()
        .get(callback.as_str())
        .send()
        .await?
        .error_for_status()?;
    Ok(())
}

fn usage_response() -> ResponseTemplate {
    ResponseTemplate::new(/*s*/ 200).set_body_json(serde_json::json!({
        "reached": false,
        "usage_periods": [{
            "period": "month",
            "period_start": 1793491200,
            "period_end": 1796083200,
            "current_usage_amount": {"amount": "8.95", "unit": "usd"},
            "effective_usage_limit": {"amount": "10.00", "unit": "usd"}
        }]
    }))
}

fn catalog_response() -> ResponseTemplate {
    let model = codex_protocol::openai_models::ModelInfo {
        visibility: codex_protocol::openai_models::ModelVisibility::List,
        ..codex_models_manager::model_info::model_info_from_slug("gateway-coder")
    };
    ResponseTemplate::new(/*s*/ 200).set_body_json(codex_protocol::openai_models::ModelsResponse {
        models: vec![model],
    })
}

async fn chained_gateway(
    home: &TempDir,
    gateway: &MockServer,
    expected_logins: u64,
) -> Result<TestAppServer> {
    let url = gateway.uri();
    std::fs::write(
        home.path().join("config.toml"),
        format!(
            r#"
model_provider = "gateway"
model = "gateway-coder"
[model_providers.gateway]
name = "Test gateway"
base_url = "{url}/v1"
model_catalog_url = "{url}/v1/models"
usage_url = "{url}/v1/usage/me"
[model_providers.gateway.gateway_oauth.gateway_sso]
authorization_url = "{url}/work/authorize"
token_url = "{url}/work/token"
client_id = "work"
credentials_store = "file"
delivery = {{ kind = "header", name = "X-Gateway-Authorization" }}
[model_providers.gateway.gateway_oauth.backend]
authorization_url = "{url}/inference/authorize"
token_url = "{url}/inference/token"
device_authorization_url = "{url}/inference/devicecode"
client_id = "inference"
credentials_store = "file"
delivery = {{ kind = "header", name = "Authorization" }}
"#
        ),
    )?;
    for issuer in ["work", "inference"] {
        Mock::given(method("POST"))
            .and(path(format!("/{issuer}/token")))
            .and(body_string_contains(format!("client_id={issuer}")))
            .respond_with(
                ResponseTemplate::new(/*s*/ 200).set_body_json(serde_json::json!({
                    "access_token": format!("{issuer}-access"), "expires_in": 3600,
                })),
            )
            .expect(expected_logins)
            .mount(gateway)
            .await;
    }
    gateway_server(home.path()).await
}

async fn mount_chained_endpoints(gateway: &MockServer) -> responses::ResponseMock {
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .and(header("x-gateway-authorization", "Bearer work-access"))
        .and(header("authorization", "Bearer inference-access"))
        .respond_with(catalog_response())
        .expect(1..)
        .mount(gateway)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/usage/me"))
        .and(header("x-gateway-authorization", "Bearer work-access"))
        .and(|request: &wiremock::Request| !request.headers.contains_key("authorization"))
        .respond_with(usage_response())
        .expect(1..)
        .mount(gateway)
        .await;
    responses::mount_sse_once(gateway, responses::sse_completed("resp-1")).await
}

async fn sign_in_to_company(server: &mut TestAppServer) -> Result<i64> {
    let login = server
        .send_raw_request(
            "account/gatewayOAuth/login",
            Some(serde_json::json!({"modelProvider": "gateway"})),
        )
        .await?;
    let company = gateway_login_prompt(server).await?;
    assert_eq!(company.path(), "/work/authorize");
    complete_browser_sign_in(company).await?;
    Ok(login)
}

async fn sign_in_until_inference_prompt(server: &mut TestAppServer) -> Result<(i64, url::Url)> {
    let login = sign_in_to_company(server).await?;
    let upstream = gateway_login_prompt(server).await?;
    assert_eq!(upstream.path(), "/inference/authorize");
    Ok((login, upstream))
}

async fn resume_inference_sign_in(server: &mut TestAppServer) -> Result<()> {
    let retry = server
        .send_raw_request("account/gatewayOAuth/login", /*params*/ None)
        .await?;
    let remaining = gateway_login_prompt(server).await?;
    assert_eq!(remaining.path(), "/inference/authorize");
    complete_browser_sign_in(remaining).await?;
    let _: GatewayOAuthLoginResponse = server.read_response(retry).await?;
    Ok(())
}

async fn assert_gateway_error(
    server: &mut TestAppServer,
    request: i64,
    expected: &str,
) -> Result<()> {
    let err = timeout(
        TIMEOUT,
        server.read_stream_until_error_message(RequestId::Integer(request)),
    )
    .await??;
    assert!(
        err.error.message.contains(expected),
        "{}",
        err.error.message
    );
    Ok(())
}

async fn assert_model_list_needs_login(server: &mut TestAppServer) -> Result<()> {
    let list = server.send_list_models_request(Default::default()).await?;
    assert_gateway_error(server, list, "Gateway sign-in required").await
}

async fn gateway_turn(server: &mut TestAppServer, thread_id: &str) -> Result<TurnStatus> {
    let completed = server
        .start_turn_and_wait_for_completion(TurnStartParams {
            thread_id: thread_id.to_owned(),
            input: vec![UserInput::Text {
                text: "hello".into(),
                text_elements: vec![],
            }],
            ..Default::default()
        })
        .await?;
    Ok(completed.turn.status)
}

async fn complete_gateway_login(server: &mut TestAppServer) -> Result<()> {
    let (login, upstream) = sign_in_until_inference_prompt(server).await?;
    complete_browser_sign_in(upstream).await?;
    let _: GatewayOAuthLoginResponse = server.read_response(login).await?;
    Ok(())
}

#[tokio::test]
async fn reconnecting_to_an_inactive_gateway_prompts_after_restart() -> Result<()> {
    let home = TempDir::new()?;
    let gateway = MockServer::start().await;
    let mut first = chained_gateway(&home, &gateway, /*expected_logins*/ 2).await?;
    complete_gateway_login(&mut first).await?;
    first.shutdown_gracefully().await?;

    // Start with a different provider so startup doesn't read either saved sign-in.
    let path = home.path().join("config.toml");
    let config = std::fs::read_to_string(&path)?;
    std::fs::write(
        path,
        config.replace(
            r#"model_provider = "gateway""#,
            r#"model_provider = "openai""#,
        ),
    )?;
    let mut restarted = gateway_server(home.path()).await?;
    complete_gateway_login(&mut restarted).await
}

#[tokio::test]
async fn logout_preserves_company_sign_in_while_another_client_signs_in_upstream() -> Result<()> {
    let home = TempDir::new()?;
    let gateway = MockServer::start().await;
    let mut first = chained_gateway(&home, &gateway, /*expected_logins*/ 1).await?;
    sign_in_until_inference_prompt(&mut first).await?;

    let mut second = gateway_server(home.path()).await?;
    let logout = second.send_logout_account_request().await?;
    assert_gateway_error(
        &mut second,
        logout,
        "sign-in for this credential is in progress",
    )
    .await?;

    cancel_gateway(&mut first).await?;
    resume_inference_sign_in(&mut second).await
}

#[tokio::test]
async fn chained_gateway_resumes_sign_in_before_sending_model_requests() -> Result<()> {
    let home = TempDir::new()?;
    let gateway = MockServer::start().await;
    let mut server = chained_gateway(&home, &gateway, /*expected_logins*/ 2).await?;
    let response = mount_chained_endpoints(&gateway).await;
    let signed_out = read_gateway(&mut server).await?;
    assert!(!signed_out.supports_device_auth);

    sign_in_until_inference_prompt(&mut server).await?;
    let progress = read_gateway(&mut server).await?;
    assert_eq!(progress.status, Some(GatewayOAuthStatus::Started));
    cancel_gateway(&mut server).await?;
    // The login RPC can return one device code once only the upstream is missing.
    assert!(read_gateway(&mut server).await?.supports_device_auth);

    // Model discovery needs both credentials, even after company SSO succeeds.
    assert_model_list_needs_login(&mut server).await?;
    let requests = gateway.received_requests().await.unwrap();
    assert!(requests.iter().all(|r| r.url.path().ends_with("/token")));

    resume_inference_sign_in(&mut server).await?;
    assert_eq!(
        read_gateway(&mut server).await?.status,
        Some(GatewayOAuthStatus::Succeeded)
    );

    let list = server.send_list_models_request(Default::default()).await?;
    let models: codex_app_server_protocol::ModelListResponse = server.read_response(list).await?;
    assert_eq!(models.data[0].id, "gateway-coder");
    let usage = server.send_get_account_rate_limits_request().await?;
    let _: codex_app_server_protocol::GetAccountRateLimitsResponse =
        server.read_response(usage).await?;

    let thread = server.start_thread(ThreadStartParams::default()).await?;
    assert_eq!(
        gateway_turn(&mut server, &thread.thread.id).await?,
        TurnStatus::Completed
    );
    let request = response.single_request();
    assert_eq!(
        request.header("x-gateway-authorization").as_deref(),
        Some("Bearer work-access")
    );
    assert_eq!(
        request.header("authorization").as_deref(),
        Some("Bearer inference-access")
    );

    // A gateway can reject a locally valid token. Let the user explicitly reconnect.
    sign_in_until_inference_prompt(&mut server).await?;
    cancel_gateway(&mut server).await?;

    // The old inference token hasn't expired. Retry must still reopen that
    // sign-in without repeating the company sign-in that just succeeded.
    resume_inference_sign_in(&mut server).await?;

    let logout = server.send_logout_account_request().await?;
    let _: LogoutAccountResponse = server.read_response(logout).await?;
    assert_eq!(read_gateway(&mut server).await?, signed_out);
    Ok(())
}

#[tokio::test]
async fn gateway_oauth_without_api_key_discovers_explicit_catalog_by_default() -> Result<()> {
    let home = TempDir::new()?;
    let gateway = MockServer::start().await;
    let url = gateway.uri();
    std::fs::write(
        home.path().join("config.toml"),
        format!(
            r#"
model_provider = "gateway"
[model_providers.gateway]
name = "Test gateway"
base_url = "{url}/v1"
model_catalog_url = "{url}/catalog"
[model_providers.gateway.gateway_oauth]
authorization_url = "{url}/authorize"
token_url = "{url}/token"
client_id = "catalog-test"
credentials_store = "file"
"#
        ),
    )?;
    Mock::given(method("GET"))
        .and(path("/catalog"))
        .and(wiremock::matchers::header(
            "authorization",
            "Bearer gateway-access",
        ))
        .respond_with(catalog_response())
        .expect(1..)
        .mount(&gateway)
        .await;
    let mut server = gateway_server(home.path()).await?;
    login_to_gateway(&mut server, &gateway).await?;
    let response: codex_app_server_protocol::ModelListResponse = server
        .request(|request_id| ClientRequest::ModelList {
            request_id,
            params: Default::default(),
        })
        .await?;
    let ids: Vec<_> = response.data.into_iter().map(|model| model.id).collect();
    assert_eq!(ids, ["gateway-coder"]);
    Ok(())
}

#[tokio::test]
async fn file_credentials_reuse_gateway_login_until_account_logout() -> Result<()> {
    let home = TempDir::new()?;
    let oauth = MockServer::start().await;
    // Exercise the managed provider definition used by headless installations.
    std::fs::write(
        home.path().join("requirements.toml"),
        format!("{}\ncredentials_store = 'file'\n", gateway_config(&oauth)),
    )?;
    let mut server = gateway_server(home.path()).await?;
    login_to_gateway(&mut server, &oauth).await?;
    server.shutdown_gracefully().await?;

    let path = home.path().join("secrets/gateway_oauth.json");
    assert!(path.is_file());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(path)?.permissions().mode() & 0o777, 0o600);
    }
    let mut restarted = gateway_server(home.path()).await?;
    assert_eq!(
        read_gateway(&mut restarted).await?.status,
        Some(GatewayOAuthStatus::Succeeded)
    );

    let logout = restarted.send_logout_account_request().await?;
    let _: LogoutAccountResponse = restarted.read_response(logout).await?;
    let logged_out = read_gateway(&mut restarted).await?;
    assert!(logged_out.required);
    assert_eq!(logged_out.status, Some(GatewayOAuthStatus::NotReady));
    restarted.shutdown_gracefully().await?;

    let mut reopened = gateway_server(home.path()).await?;
    assert_eq!(read_gateway(&mut reopened).await?, logged_out);
    Ok(())
}

#[tokio::test]
async fn logout_waits_for_gateway_login_to_release_its_reservation() -> Result<()> {
    let home = TempDir::new()?;
    let oauth = MockServer::start().await;
    std::fs::write(
        home.path().join("config.toml"),
        format!("{}\ncredentials_store = 'file'\n", gateway_config(&oauth)),
    )?;
    let mut server = gateway_server(home.path()).await?;
    server
        .send_raw_request("account/gatewayOAuth/login", /*params*/ None)
        .await?;
    gateway_login_prompt(&mut server).await?;
    let logout = server.send_logout_account_request().await?;
    let _: LogoutAccountResponse = timeout(TIMEOUT, server.read_response(logout)).await??;
    assert_eq!(
        read_gateway(&mut server).await?.status,
        Some(GatewayOAuthStatus::NotReady)
    );
    Ok(())
}

#[tokio::test]
async fn device_login_sends_the_code_and_can_refresh_without_another_sign_in() -> Result<()> {
    let oauth = MockServer::start().await;
    let _device_grant = mount_device_code_grant(
        &oauth,
        ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "access_token": "first-access", "refresh_token": "first-refresh",
            "token_type": "Bearer", "expires_in": 1,
        })),
    )
    .await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .and(body_string_contains("refresh_token=first-refresh"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "access_token": "refreshed-access", "token_type": "Bearer", "expires_in": 3600,
        })))
        .expect(1)
        .mount(&oauth)
        .await;
    let home = TempDir::new()?;
    let config = gateway_config(&oauth).replace("model_provider = \"gateway\"\n", "");
    let path = home.path().join("requirements.toml");
    let config = format!(
        "{config}\ndevice_authorization_url = '{}/devicecode'\ncredentials_store = 'file'\n",
        oauth.uri()
    );
    std::fs::write(home.path().join("config.toml"), "model_provider = 'openai'")?;
    std::fs::write(
        &path,
        format!("allowed_model_providers = ['openai']\n{config}"),
    )?;
    let mut server = gateway_server(home.path()).await?;
    assert!(!read_gateway(&mut server).await?.required);

    // Revoke the saved default and approve the gateway while the server is running.
    std::fs::write(
        path,
        format!("allowed_model_providers = ['gateway']\n{config}"),
    )?;

    let params = serde_json::json!({"modelProvider": "gateway", "deviceAuth": true});
    let login = server
        .send_raw_request("account/gatewayOAuth/login", Some(params.clone()))
        .await?;
    let response: GatewayOAuthLoginResponse = server.read_response(login).await?;
    let prompt = response.prompt.context("missing gateway device prompt")?;
    assert_eq!(prompt.verification_url, "https://login.example/device");
    assert_eq!(prompt.user_code, "ABCD-EFGH");
    timeout(
        TIMEOUT,
        server.read_stream_until_matching_notification("device login completed", |notification| {
            notification.method == "account/gatewayOAuth/changed"
                && notification.params.as_ref().is_some_and(|params| {
                    params["loginId"].as_str() == Some(prompt.login_id.as_str())
                        && params["status"] == "succeeded"
                })
        }),
    )
    .await??;

    // The first token is already due for refresh. The issuer expects exactly one device grant.
    let retry = server
        .send_raw_request("account/gatewayOAuth/login", Some(params))
        .await?;
    let reused: GatewayOAuthLoginResponse = server.read_response(retry).await?;
    assert!(reused.prompt.is_none());
    let read = server
        .send_raw_request(
            "account/gatewayOAuth/read",
            Some(serde_json::json!({"modelProvider": "gateway"})),
        )
        .await?;
    let state: GatewayOAuthReadResponse = server.read_response(read).await?;
    assert!(state.supports_device_auth);
    assert_eq!(state.status, Some(GatewayOAuthStatus::Succeeded));
    Ok(())
}

#[tokio::test]
async fn token_exchange_failure_completes_login_and_updates_readiness() -> Result<()> {
    let home = TempDir::new()?;
    let oauth = MockServer::start().await;
    let secret = "issuer-query-credential";
    Mock::given(method("POST"))
        .and(path("/token"))
        .and(body_string_contains("grant_type=authorization_code"))
        .and(body_string_contains("code=accepted"))
        .respond_with(
            ResponseTemplate::new(/*s*/ 400)
                .insert_header("x-request-id", secret)
                .set_body_json(serde_json::json!({
                    "error": "invalid_grant", "error_description": secret,
                })),
        )
        .expect(/*r*/ 1)
        .mount(&oauth)
        .await;
    std::fs::write(
        home.path().join("config.toml"),
        gateway_config(&oauth).replace(
            "/authorize\"",
            &format!("/authorize?issuer_secret={secret}\""),
        ),
    )?;
    let mut server = gateway_server(home.path()).await?;
    let login = server
        .send_raw_request("account/gatewayOAuth/login", /*params*/ None)
        .await?;
    let authorization_url = gateway_login_prompt(&mut server).await?;
    let query = authorization_url
        .query_pairs()
        .into_owned()
        .collect::<std::collections::HashMap<_, _>>();
    let mut callback = url::Url::parse(query.get("redirect_uri").context("callback URI")?)?;
    callback
        .query_pairs_mut()
        .append_pair("code", "accepted")
        .append_pair("state", query.get("state").context("OAuth state")?);
    codex_login::default_client::create_client_without_request_logging()
        .get(callback.as_str())
        .send()
        .await?
        .error_for_status()?;
    let error = timeout(
        TIMEOUT,
        server.read_stream_until_error_message(RequestId::Integer(login)),
    )
    .await??;
    let message = "Gateway sign-in failed; check the gateway configuration and credential store.";
    assert_eq!(error.error.message, message);
    let changed = timeout(
        TIMEOUT,
        server.read_stream_until_matching_notification("gateway login failure", |notification| {
            notification.method == "account/gatewayOAuth/changed"
                && notification
                    .params
                    .as_ref()
                    .is_some_and(|params| params["status"] == "failed")
        }),
    )
    .await??;
    assert_eq!(
        serde_json::from_value::<GatewayOAuthChangedNotification>(
            changed.params.context("gateway status")?
        )?,
        GatewayOAuthChangedNotification {
            login_id: None,
            provider_id: "gateway".into(),
            status: GatewayOAuthStatus::Failed,
            auth_url: None,
            error: Some(message.into()),
        }
    );
    let state: GatewayOAuthReadResponse = read_gateway(&mut server).await?;
    assert_eq!(
        state,
        GatewayOAuthReadResponse {
            provider_id: "gateway".to_string(),
            provider_name: "Test gateway".to_string(),
            required: true,
            supports_device_auth: false,
            status: Some(GatewayOAuthStatus::Failed),
            error: Some(error.error.message),
        }
    );
    Ok(())
}

#[tokio::test]
async fn read_and_cancel_without_gateway_oauth() -> Result<()> {
    let home = TempDir::new()?;
    let mut server = gateway_server(home.path()).await?;
    let state: GatewayOAuthReadResponse = read_gateway(&mut server).await?;
    assert_eq!(
        (state.required, state.status, state.error),
        (false, None, None)
    );
    let response: GatewayOAuthCancelResponse = cancel_gateway(&mut server).await?;
    assert_eq!(response, GatewayOAuthCancelResponse {});
    let login = server
        .send_raw_request("account/gatewayOAuth/login", /*params*/ None)
        .await?;
    let error = timeout(
        TIMEOUT,
        server.read_stream_until_error_message(RequestId::Integer(login)),
    )
    .await??;
    assert_eq!(
        error.error.message,
        "The selected provider does not use gateway OAuth"
    );
    Ok(())
}

#[tokio::test]
async fn primary_account_is_required_before_gateway_login() -> Result<()> {
    let home = TempDir::new()?;
    let oauth = MockServer::start().await;
    let config = gateway_config(&oauth).replace(
        "wire_api = \"responses\"",
        "wire_api = \"responses\"\nrequires_openai_auth = true",
    );
    std::fs::write(home.path().join("config.toml"), config)?;
    let mut server = gateway_server(home.path()).await?;
    let login = server
        .send_raw_request("account/gatewayOAuth/login", /*params*/ None)
        .await?;
    let error = timeout(
        TIMEOUT,
        server.read_stream_until_error_message(RequestId::Integer(login)),
    )
    .await??;
    assert_eq!(
        error.error.message,
        "Sign in to your primary account before signing in to the gateway"
    );
    assert!(oauth.received_requests().await.unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn read_is_passive_and_canceled_login_can_be_retried_immediately() -> Result<()> {
    let home = TempDir::new()?;
    let oauth = MockServer::start().await;
    let config = gateway_config(&oauth);
    std::fs::write(home.path().join("config.toml"), &config)?;
    let mut server = gateway_server(home.path()).await?;
    let state: GatewayOAuthReadResponse = read_gateway(&mut server).await?;
    assert_eq!(
        state,
        GatewayOAuthReadResponse {
            provider_id: "gateway".to_string(),
            provider_name: "Test gateway".to_string(),
            required: true,
            supports_device_auth: false,
            status: Some(GatewayOAuthStatus::NotReady),
            error: None
        }
    );
    assert!(oauth.received_requests().await.unwrap().is_empty());
    let expected = GatewayOAuthChangedNotification {
        login_id: None,
        provider_id: "gateway".to_string(),
        status: GatewayOAuthStatus::NotReady,
        auth_url: None,
        error: None,
    };
    // Consume the initial readiness change before checking repeated request failures.
    let changed: GatewayOAuthChangedNotification = timeout(
        TIMEOUT,
        server.read_notification("account/gatewayOAuth/changed"),
    )
    .await??;
    assert_eq!(changed, expected);
    for _ in 0..2 {
        let models = server
            .send_raw_request("model/list", Some(serde_json::json!({})))
            .await?;
        let error = timeout(
            TIMEOUT,
            server.read_stream_until_error_message(RequestId::Integer(models)),
        )
        .await??;
        assert!(error.error.message.contains("Gateway sign-in required"));
        let changed: GatewayOAuthChangedNotification = timeout(
            TIMEOUT,
            server.read_notification("account/gatewayOAuth/changed"),
        )
        .await??;
        assert_eq!(changed, expected);
    }
    let login = server
        .send_raw_request("account/gatewayOAuth/login", /*params*/ None)
        .await?;
    let url = gateway_login_prompt(&mut server).await?;
    assert!(
        url.as_str()
            .starts_with(&format!("{}/authorize?", oauth.uri()))
    );
    let state: GatewayOAuthReadResponse = read_gateway(&mut server).await?;
    assert_eq!(state.status, Some(GatewayOAuthStatus::Started));
    let duplicate = server
        .send_raw_request("account/gatewayOAuth/login", /*params*/ None)
        .await?;
    let error = timeout(
        TIMEOUT,
        server.read_stream_until_error_message(RequestId::Integer(duplicate)),
    )
    .await??;
    assert_eq!(
        error.error.message,
        "Gateway sign-in is already in progress"
    );
    let _: GatewayOAuthCancelResponse = cancel_gateway(&mut server).await?;
    // Retry on the cancel acknowledgment, without waiting for the old login response.
    let retry = server
        .send_raw_request("account/gatewayOAuth/login", /*params*/ None)
        .await?;
    gateway_login_prompt(&mut server).await?;
    let _: GatewayOAuthCancelResponse = cancel_gateway(&mut server).await?;
    for request_id in [login, retry] {
        let error = timeout(
            TIMEOUT,
            server.read_stream_until_error_message(RequestId::Integer(request_id)),
        )
        .await??;
        assert_eq!(error.error.message, "Gateway sign-in was canceled");
    }
    assert!(oauth.received_requests().await.unwrap().is_empty());

    let state: GatewayOAuthReadResponse = read_gateway(&mut server).await?;
    assert_eq!(
        (state.status, state.error),
        (
            Some(GatewayOAuthStatus::Failed),
            Some("Gateway sign-in was canceled".to_string())
        )
    );

    Ok(())
}

#[tokio::test]
async fn disconnect_cancels_only_the_owning_connections_login() -> Result<()> {
    use super::connection_handling_websocket::connect_websocket;
    use super::connection_handling_websocket::read_error_for_id;
    use super::connection_handling_websocket::read_notification_for_method;
    use super::connection_handling_websocket::read_response_for_id;
    use super::connection_handling_websocket::send_request;
    use super::connection_handling_websocket::spawn_websocket_server;
    let home = TempDir::new()?;
    let oauth = MockServer::start().await;
    std::fs::write(home.path().join("config.toml"), gateway_config(&oauth))?;
    let (mut process, address) = spawn_websocket_server(home.path()).await?;
    let mut owner = connect_websocket(address).await?;
    let mut observer = connect_websocket(address).await?;
    send_request(&mut owner, "initialize", /*id*/ 1, Some(serde_json::json!({"clientInfo": {"name": "gateway-owner", "version": "1"}, "capabilities": {"experimentalApi": true, "explicitGatewayOauth": true}}))).await?;
    read_response_for_id(&mut owner, /*id*/ 1).await?;
    send_request(&mut observer, "initialize", /*id*/ 1, Some(serde_json::json!({"clientInfo": {"name": "gateway-observer", "version": "1"}, "capabilities": {"experimentalApi": true}}))).await?;
    read_response_for_id(&mut observer, /*id*/ 1).await?;
    // A legacy connection cannot undo another connection's explicit opt-in.
    send_request(
        &mut observer,
        "model/list",
        /*id*/ 0,
        Some(serde_json::json!({})),
    )
    .await?;
    let error = read_error_for_id(&mut observer, /*id*/ 0).await?;
    assert!(error.error.message.contains("Gateway sign-in required"));
    send_request(
        &mut owner,
        "account/gatewayOAuth/login",
        /*id*/ 2,
        /*params*/ None,
    )
    .await?;
    // Startup can publish readiness before the login request starts authorization.
    timeout(TIMEOUT, async {
        loop {
            let changed =
                read_notification_for_method(&mut observer, "account/gatewayOAuth/changed").await?;
            if changed
                .params
                .as_ref()
                .and_then(|params| params["status"].as_str())
                == Some("started")
            {
                return anyhow::Ok(());
            }
        }
    })
    .await??;
    send_request(
        &mut observer,
        "account/gatewayOAuth/cancel",
        /*id*/ 2,
        /*params*/ None,
    )
    .await?;
    let error = read_error_for_id(&mut observer, /*id*/ 2).await?;
    assert_eq!(
        error.error.message,
        "Gateway sign-in belongs to another connection"
    );
    owner.close(/*msg*/ None).await?;
    let canceled =
        read_notification_for_method(&mut observer, "account/gatewayOAuth/changed").await?;
    assert_eq!(canceled.params.unwrap()["status"], "failed");
    send_request(
        &mut observer,
        "account/gatewayOAuth/login",
        /*id*/ 3,
        /*params*/ None,
    )
    .await?;
    let started =
        read_notification_for_method(&mut observer, "account/gatewayOAuth/changed").await?;
    assert_eq!(started.params.unwrap()["status"], "started");
    send_request(
        &mut observer,
        "account/gatewayOAuth/cancel",
        /*id*/ 4,
        /*params*/ None,
    )
    .await?;
    // Stop the test process after observing that a new connection can own a new login.
    process.kill().await?;
    Ok(())
}

#[tokio::test]
async fn initialization_selects_legacy_or_explicit_gateway_login() -> Result<()> {
    for (explicit, device_auth) in [(false, false), (false, true), (true, false), (true, true)] {
        let home = TempDir::new()?;
        let oauth = MockServer::start().await;
        // Force automatic authorization to fail before launching a real browser.
        let callback = std::net::TcpListener::bind("127.0.0.1:0")?;
        let port = callback.local_addr()?.port();
        let mut config = format!("{}\nredirect_port = {port}\n", gateway_config(&oauth));
        if device_auth {
            config.push_str(&format!(
                "device_authorization_url = '{}/devicecode'\n",
                oauth.uri()
            ));
        }
        std::fs::write(home.path().join("config.toml"), &config)?;
        let mut server = TestAppServer::builder()
            .with_codex_home(home.path())
            .with_env_overrides(&[("SSH_TTY", Some("/dev/pts/0"))])
            .build()
            .await?;
        server
            .initialize_with_capabilities(
                ClientInfo {
                    name: "gateway-compat-test".into(),
                    title: None,
                    version: "1".into(),
                },
                Some(InitializeCapabilities {
                    explicit_gateway_oauth: explicit,
                    experimental_api: true,
                    ..Default::default()
                }),
            )
            .await?;
        std::fs::write(
            home.path().join("config.toml"),
            config.replace("app-server-explicit-test", "gateway-after-initialize"),
        )?;
        let thread = server
            .send_thread_start_request_with_auto_env(ThreadStartParams::default())
            .await?;
        let thread: ThreadStartResponse = server.read_response(thread).await?;
        let turn = server
            .send_turn_start_request(TurnStartParams {
                thread_id: thread.thread.id,
                input: vec![UserInput::Text {
                    text: "hello".into(),
                    text_elements: vec![],
                }],
                ..Default::default()
            })
            .await?;
        let _: TurnStartResponse = server.read_response(turn).await?;
        let completed: TurnCompletedNotification =
            timeout(TIMEOUT, server.read_notification("turn/completed")).await??;
        assert_eq!(completed.turn.status, TurnStatus::Failed);
        assert_eq!(
            completed.turn.error.context("gateway failure")?.message,
            if explicit {
                "Gateway sign-in required. Choose Sign in or Reconnect, then retry your request"
                    .to_string()
            } else if device_auth {
                codex_login::OAuthSessionError::DeviceLoginRequired.to_string()
            } else {
                "Gateway OAuth authentication failed; check the gateway configuration and credential store.".to_string()
            }
        );
        assert!(oauth.received_requests().await.unwrap().is_empty());
    }
    Ok(())
}

/// A different redirect port does not give an alias its own grant or status.
#[tokio::test]
async fn selected_gateway_read_notifies_matching_providers() -> Result<()> {
    let home = TempDir::new()?;
    let oauth = MockServer::start().await;
    let config = gateway_config(&oauth).replace(
        "model_provider = \"gateway\"",
        "model_provider = \"openai\"",
    );
    let alias = config[config.find("[model_providers.gateway]").unwrap()..]
        .replace("model_providers.gateway", "model_providers.alias");
    std::fs::write(
        home.path().join("config.toml"),
        format!("{config}\n{alias}\nredirect_port = 1456\n"),
    )?;
    let mut server = gateway_server(home.path()).await?;
    assert!(!read_gateway(&mut server).await?.required);
    let id = server
        .send_raw_request(
            "account/gatewayOAuth/read",
            Some(serde_json::json!({"modelProvider": "gateway"})),
        )
        .await?;
    let state: GatewayOAuthReadResponse = server.read_response(id).await?;
    assert_eq!(
        state,
        GatewayOAuthReadResponse {
            provider_id: "gateway".into(),
            provider_name: "Test gateway".into(),
            required: true,
            supports_device_auth: false,
            status: Some(GatewayOAuthStatus::NotReady),
            error: None,
        }
    );
    let mut providers = Vec::new();
    for _ in 0..2 {
        let change: GatewayOAuthChangedNotification = timeout(
            TIMEOUT,
            server.read_notification("account/gatewayOAuth/changed"),
        )
        .await??;
        assert_eq!(change.status, GatewayOAuthStatus::NotReady);
        assert_eq!(change.auth_url, None);
        providers.push(change.provider_id);
    }
    providers.sort();
    assert_eq!(providers, ["alias", "gateway"]);
    assert!(oauth.received_requests().await.unwrap().is_empty());
    Ok(())
}

#[test_case::test_case(false; "gateway bearer")]
#[test_case::test_case(true; "ChatGPT and gateway OAuth")]
#[tokio::test]
async fn provider_usage_uses_existing_oauth_session_without_interactive_login(
    requires_openai_auth: bool,
) -> Result<()> {
    let home = TempDir::new()?;
    let gateway = MockServer::start().await;
    let url = gateway.uri();
    let delivery = if requires_openai_auth {
        app_test_support::write_chatgpt_auth(
            home.path(),
            app_test_support::ChatGptAuthFixture::new("chatgpt-token")
                .account_id("account-123")
                .plan_type("pro"),
            codex_config::types::AuthCredentialsStoreMode::File,
        )?;
        r#"delivery = { kind = "header", name = "X-Gateway-Authorization" }"#
    } else {
        ""
    };
    std::fs::write(
        home.path().join("config.toml"),
        format!(
            r#"
model_provider = "gateway"
chatgpt_base_url = "{url}/backend-api"
[model_providers.gateway]
name = "Test gateway"
base_url = "{url}/v1"
requires_openai_auth = {requires_openai_auth}
usage_url = "{url}/v1/usage/me"
[model_providers.gateway.gateway_oauth]
authorization_url = "{url}/authorize"
token_url = "{url}/token"
client_id = "usage-test"
credentials_store = "file"
{delivery}
"#
        ),
    )?;
    let usage = Mock::given(method("GET")).and(path("/v1/usage/me"));
    let usage = if requires_openai_auth {
        usage
            .and(wiremock::matchers::header(
                "authorization",
                "Bearer chatgpt-token",
            ))
            .and(wiremock::matchers::header(
                "chatgpt-account-id",
                "account-123",
            ))
            .and(wiremock::matchers::header(
                "x-gateway-authorization",
                "Bearer gateway-access",
            ))
    } else {
        usage.and(wiremock::matchers::header(
            "authorization",
            "Bearer gateway-access",
        ))
    };
    usage
        .respond_with(usage_response())
        .expect(/*r*/ 2)
        .mount(&gateway)
        .await;
    let mut server = gateway_server(home.path()).await?;
    let request = server.send_get_account_rate_limits_request().await?;
    let error = timeout(
        TIMEOUT,
        server.read_stream_until_error_message(RequestId::Integer(request)),
    )
    .await??;
    assert!(error.error.message.contains("Sign in to the gateway"));
    assert!(
        gateway
            .received_requests()
            .await
            .context("gateway request recording is disabled")?
            .iter()
            .all(|req| !matches!(req.url.path(), "/authorize" | "/token" | "/v1/usage/me"))
    );

    login_to_gateway(&mut server, &gateway).await?;
    let request = server.send_get_account_rate_limits_request().await?;
    let raw: serde_json::Value = timeout(TIMEOUT, server.read_response(request)).await??;
    assert!(raw.get("usage").is_none());
    let result: codex_app_server_protocol::GetAccountRateLimitsResponse =
        serde_json::from_value(raw)?;
    let started = server.start_thread(ThreadStartParams::default()).await?;
    let request = server
        .send_request(
            "account/rateLimits/read",
            Some(serde_json::json!({"threadId": started.thread.id})),
        )
        .await?;
    let scoped: codex_app_server_protocol::GetAccountRateLimitsResponse =
        timeout(TIMEOUT, server.read_response(request)).await??;
    assert_eq!(scoped, result);
    let snapshot = codex_app_server_protocol::RateLimitSnapshot {
        limit_id: Some("gateway".into()),
        limit_name: Some("Test gateway".into()),
        normal_model_slug: None,
        primary: None,
        secondary: None,
        credits: None,
        individual_limit: Some(codex_app_server_protocol::SpendControlLimitSnapshot {
            unit: codex_app_server_protocol::SpendControlUnit::Usd,
            limit: "10.00".into(),
            used: "8.95".into(),
            remaining_percent: 10,
            resets_at: 1796083200,
        }),
        spend_control_reached: Some(false),
        plan_type: None,
        rate_limit_reached_type: None,
    };
    assert_eq!(
        result,
        codex_app_server_protocol::GetAccountRateLimitsResponse {
            rate_limits: snapshot.clone(),
            rate_limits_by_limit_id: Some(std::collections::HashMap::from([(
                "gateway".into(),
                snapshot
            )])),
            ordinary_usage_allowed: None,
            rate_limit_reset_credits: None,
            account_id: None,
            rate_limit_upsell: None,
        }
    );
    Ok(())
}
