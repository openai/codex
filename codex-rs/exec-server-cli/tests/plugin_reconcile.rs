//! Check which registered executors expose plugin/reconcile and which login they use.

use codex_exec_server::ExecServerClient;
use codex_exec_server::ExecServerError;
use codex_exec_server::NoiseChannelIdentity;
use codex_exec_server::NoiseRendezvousConnectArgs;
use codex_exec_server::NoiseRendezvousConnectBundle;
use codex_exec_server_test_support::relay::TEST_TIMEOUT;
use codex_exec_server_test_support::relay::accept_websocket;
use codex_exec_server_test_support::relay::proxy_relay_frames;
use codex_exec_server_test_support::relay::registered_executor_public_key;
use codex_http_client::HttpClientFactory;
use codex_http_client::OutboundProxyPolicy;
use codex_utils_cargo_bin::cargo_bin;
use codex_utils_process::background_command;
use pretty_assertions::assert_eq;
use serde_json::json;
use std::fs;
use std::path::Path;
use tokio::net::TcpListener;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::ResponseTemplate;
use wiremock::matchers::header;
use wiremock::matchers::method;
use wiremock::matchers::path;

#[tokio::test]
async fn managed_executor_uses_the_placeholder_without_an_account_id() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let service = MockServer::start().await;
    let token = "access_token_placeholder";
    write_login(home.path(), token, /*account_id*/ None)?;
    let (mut child, client) = register(home.path(), &service, token, /*plugins*/ true).await?;
    assert_inventory_auth(&client, &service, token, /*account_id*/ None).await?;
    child.kill().await?;
    Ok(())
}

#[tokio::test]
async fn executor_accepts_token_rotation_but_rejects_account_switches() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let service = MockServer::start().await;
    write_login(home.path(), "original", Some("account"))?;
    let (mut child, client) = register(home.path(), &service, "original", /*plugins*/ true).await?;
    write_login(home.path(), "rotated", Some("account"))?;
    assert_inventory_auth(&client, &service, "rotated", Some("account")).await?;

    write_login(home.path(), "other-token", Some("other-account"))?;
    // Changing accounts can revoke the relay connection before the RPC replies.
    match client.reconcile_plugins().await.unwrap_err() {
        ExecServerError::Disconnected(_) => {}
        ExecServerError::Server { message, .. } => {
            assert_eq!(message, "executor plugin account changed or is unavailable");
        }
        error => return Err(error.into()),
    }
    assert!(child.try_wait()?.is_none());
    assert_eq!(service.received_requests().await.unwrap().len(), 1);
    child.kill().await?;
    Ok(())
}

#[tokio::test]
async fn registered_executor_hides_reconcile_when_plugins_are_disabled() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let service = MockServer::start().await;
    write_login(home.path(), "login", Some("account"))?;
    let (mut child, client) = register(home.path(), &service, "login", /*plugins*/ false).await?;
    let info = client.environment_info().await?;
    assert!(!info.capabilities.plugin_reconcile);
    child.kill().await?;
    Ok(())
}

async fn assert_inventory_auth(
    client: &ExecServerClient,
    service: &MockServer,
    token: &str,
    account_id: Option<&str>,
) -> anyhow::Result<()> {
    let info = client.environment_info().await?;
    assert!(info.capabilities.plugin_reconcile);
    let request = Mock::given(method("GET"))
        .and(path("/backend-api/ps/plugins/installed"))
        .and(header("authorization", format!("Bearer {token}")))
        .and(header("oai-product-sku", "tpp"));
    let request = match account_id {
        Some(id) => request.and(header("chatgpt-account-id", id)),
        None => request
            .and(|request: &wiremock::Request| !request.headers.contains_key("chatgpt-account-id")),
    };
    request
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"plugins": [], "pagination": {}})),
        )
        .expect(1)
        .mount(service)
        .await;
    client.reconcile_plugins().await?;
    Ok(())
}

fn write_login(home: &Path, token: &str, account_id: Option<&str>) -> anyhow::Result<()> {
    let claims = match account_id {
        Some(id) => json!({"https://api.openai.com/auth": {
            "chatgpt_account_id": id, "chatgpt_user_id": "user", "chatgpt_plan_type": "pro"
        }}),
        None => json!({}),
    };
    let id_token = jsonwebtoken::encode(
        &jsonwebtoken::Header::default(),
        &claims,
        &jsonwebtoken::EncodingKey::from_secret(b"executor-auth-test"),
    )?;
    let auth = json!({
        "auth_mode":"chatgpt", "tokens":{"id_token":id_token, "access_token":token,
            "refresh_token":"refresh_token", "account_id":account_id},
        "last_refresh":chrono::Utc::now(),
    });
    fs::write(home.join("auth.json"), serde_json::to_vec(&auth)?)?;
    Ok(())
}

async fn register(
    home: &Path,
    service: &MockServer,
    token: &str,
    plugins: bool,
) -> anyhow::Result<(tokio::process::Child, ExecServerClient)> {
    let config = format!(
        r#"chatgpt_base_url = "{}/backend-api/"
cli_auth_credentials_store = "file"
apps_mcp_product_sku = "tpp"
[features]
plugins = {plugins}
"#,
        service.uri()
    );
    fs::write(home.join("config.toml"), config)?;
    let registry = MockServer::start().await;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("ws://{}", listener.local_addr()?);
    Mock::given(method("POST"))
        .and(path("/cloud/environment/test/register"))
        .and(header("authorization", format!("Bearer {token}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "environment_id": "test", "url": url, "security_profile": "noise_hybrid_ik_v1",
            "executor_registration_id": "registration-1"
        })))
        .expect(1)
        .mount(&registry)
        .await;
    Mock::given(method("POST"))
        .and(path("/cloud/environment/test/validate"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"valid": true})))
        .mount(&registry)
        .await;
    let mut child =
        tokio::process::Command::from(background_command(cargo_bin("codex-exec-server")?))
            .args(["--remote", &registry.uri(), "--environment-id", "test"])
            .env_remove("CODEX_ACCESS_TOKEN")
            .env_remove("CODEX_API_KEY")
            .current_dir(home)
            .env("CODEX_HOME", home)
            .kill_on_drop(true)
            .spawn()?;
    let executor = tokio::select! {
        socket = accept_websocket(&listener, "executor") => socket?,
        status = child.wait() => anyhow::bail!("executor exited before connecting: {}", status?),
    };
    let args = NoiseRendezvousConnectArgs {
        bundle: NoiseRendezvousConnectBundle {
            http_headers: Default::default(),
            websocket_url: url,
            environment_id: "test".into(),
            executor_registration_id: "registration-1".into(),
            executor_public_key: registered_executor_public_key(&registry).await?,
            harness_key_authorization: "test".into(),
        },
        harness_identity: NoiseChannelIdentity::generate()?,
        client_name: "test".into(),
        connect_timeout: TEST_TIMEOUT,
        initialize_timeout: TEST_TIMEOUT,
        resume_session_id: None,
        http_client_factory: HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
    };
    let client = tokio::spawn(ExecServerClient::connect_noise_rendezvous(args));
    let harness = accept_websocket(&listener, "harness").await?;
    tokio::spawn(proxy_relay_frames(executor, harness, Default::default()));
    Ok((child, client.await??))
}
