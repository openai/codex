//! Exercises combined credentials and fail-closed gateway setup on the inference path.

use std::sync::Arc;

use anyhow::Result;
use codex_config::LoaderOverrides;
use codex_core::TurnInputRequest;
use codex_core::config::ConfigBuilder;
use codex_login::AuthHeaders;
use codex_login::AuthManager;
use codex_login::CodexAuth;
use codex_login::auth::AgentIdentityAuthPolicy;
use codex_model_provider::AgentIdentitySessionFallback;
use codex_model_provider::ProviderAuthScope;
use codex_model_provider::create_model_provider;
use codex_model_provider::test_support::seed_gateway_auth;
use codex_model_provider_info::ModelProviderInfo;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::SessionSource;
use codex_protocol::user_input::UserInput;
use core_test_support::responses;
use core_test_support::test_codex::TestCodex;
use core_test_support::test_codex::test_codex;
use core_test_support::wait_for_event;
use http::HeaderMap;
use http::HeaderName;
use http::HeaderValue;
use http::header::AUTHORIZATION;
use pretty_assertions::assert_eq;
use serde_json::json;
use tempfile::TempDir;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::ResponseTemplate;
use wiremock::matchers::method;
use wiremock::matchers::path;

fn gateway_export_settings(token_path: &std::path::Path) -> Result<String> {
    let path_arg = serde_json::to_string(token_path)?;
    let command = if cfg!(windows) {
        format!("command = 'cmd.exe'\nargs = ['/D', '/C', 'type', {path_arg}]")
    } else {
        format!("command = 'cat'\nargs = [{path_arg}]")
    };
    Ok(format!(
        "delivery = {{ kind = 'cookie', name = 'gateway' }}\n[gateway_oauth.credential_export]\n{command}"
    ))
}

pub(super) async fn command_gateway(
    server: &MockServer,
    token_path: &std::path::Path,
) -> Result<TestCodex> {
    let provider: ModelProviderInfo = toml::from_str(&format!(
        r#"
name = "gateway"
base_url = "{base}/v1"
requires_openai_auth = true
[gateway_oauth]
{gateway_settings}
"#,
        base = server.uri(),
        gateway_settings = gateway_export_settings(token_path)?
    ))?;
    test_codex()
        .with_auth(CodexAuth::from_api_key("primary"))
        .with_config(move |config| config.model_provider = provider)
        .build_with_auto_env(server)
        .await
}

#[test_case::test_case("second", None; "uses_new_export")]
#[test_case::test_case("", Some("Gateway credential export must print one access token"); "reports_invalid_export")]
#[tokio::test]
async fn command_gateway_reexports_after_401(
    next_export: &'static str,
    expected_error: Option<&'static str>,
) -> Result<()> {
    let server = MockServer::start().await;
    let source = TempDir::new()?;
    let token_path = source.path().join("access-token");
    std::fs::write(&token_path, "first")?;
    let test = command_gateway(&server, &token_path).await?;
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .and(wiremock::matchers::header("cookie", "gateway=first"))
        .respond_with(move |_: &wiremock::Request| {
            std::fs::write(&token_path, next_export).expect("change the export for the retry");
            ResponseTemplate::new(401)
        })
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .and(wiremock::matchers::header("cookie", "gateway=second"))
        .respond_with(responses::sse_response(responses::sse(vec![
            responses::ev_completed("response"),
        ])))
        .expect(u64::from(expected_error.is_none()))
        .mount(&server)
        .await;
    assert_eq!(run_gateway_turn(&test).await?.as_deref(), expected_error);
    server.verify().await;
    Ok(())
}

#[tokio::test]
async fn command_gateway_authenticates_without_an_oauth_grant_and_caches_the_token() -> Result<()> {
    let server = MockServer::start().await;
    let source = TempDir::new()?;
    let token_path = source.path().join("access-token");
    std::fs::write(&token_path, "")?;
    let test = command_gateway(&server, &token_path).await?;
    let completed =
        responses::sse_response(responses::sse(vec![responses::ev_completed("response")]));
    let requests =
        responses::mount_response_sequence(&server, vec![completed.clone(), completed]).await;
    assert_eq!(
        run_gateway_turn(&test).await?.as_deref(),
        Some("Gateway credential export must print one access token"),
    );
    std::fs::write(&token_path, "opaque,token\n")?;
    assert_eq!(run_gateway_turn(&test).await?, None);
    std::fs::remove_file(token_path)?;
    assert_eq!(run_gateway_turn(&test).await?, None);
    let headers: Vec<_> = requests
        .requests()
        .iter()
        .map(|r| (r.header("authorization"), r.header("cookie")))
        .collect();
    assert_eq!(
        headers,
        vec![
            (
                Some("Bearer primary".to_string()),
                Some("gateway=opaque,token".to_string())
            );
            2
        ]
    );
    Ok(())
}

#[tokio::test]
async fn inference_sends_chatgpt_and_gateway_credentials_to_the_configured_headers() -> Result<()> {
    sample_with_gateway(
        "requires_openai_auth = true",
        "delivery = { kind = 'header', name = 'x-gateway-auth' }",
        CodexAuth::from_external_chatgpt_tokens(
            "header.e30.sig",
            "test-account",
            /*chatgpt_plan_type*/ None,
        )?,
        &[
            ("authorization", "Bearer header.e30.sig"),
            ("x-gateway-auth", "Bearer gateway-token"),
            ("chatgpt-account-id", "test-account"),
        ],
        /*expected_error*/ None,
    )
    .await
}

#[tokio::test]
async fn inference_forwards_openai_credentials_to_the_configured_gateway() -> Result<()> {
    sample_with_gateway(
        "requires_openai_auth = true",
        "openai_delivery = { kind = 'header', name = 'X-Inference-Auth' }",
        CodexAuth::from_external_chatgpt_tokens(
            "header.e30.sig",
            "test-account",
            /*chatgpt_plan_type*/ None,
        )?,
        &[
            ("authorization", "Bearer gateway-token"),
            ("x-inference-auth", "Bearer header.e30.sig"),
            ("chatgpt-account-id", "test-account"),
        ],
        /*expected_error*/ None,
    )
    .await
}

#[tokio::test]
async fn inference_preserves_the_openai_authorization_scheme() -> Result<()> {
    let authorization = HeaderMap::from_iter([(
        AUTHORIZATION,
        HeaderValue::from_static("AgentAssertion fixture"),
    )]);
    sample_with_gateway(
        "requires_openai_auth = true",
        "openai_delivery = { kind = 'header', name = 'x-inference-auth' }",
        CodexAuth::Headers(AuthHeaders::new(authorization)),
        &[
            ("authorization", "Bearer gateway-token"),
            ("x-inference-auth", "AgentAssertion fixture"),
        ],
        /*expected_error*/ None,
    )
    .await
}

#[tokio::test]
async fn inference_rejects_forwarded_credential_conflicts_without_retrying() -> Result<()> {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&server)
        .await;
    let auth = CodexAuth::Headers(AuthHeaders::new(HeaderMap::from_iter([
        (AUTHORIZATION, HeaderValue::from_static("Bearer fixture")),
        (
            HeaderName::from_static("x-inference-auth"),
            HeaderValue::from_static("existing credential"),
        ),
    ])));
    let test = gateway_codex(
        &server,
        "requires_openai_auth = true\nstream_max_retries = 2",
        "openai_delivery = { kind = 'header', name = 'x-inference-auth' }",
        auth,
        i64::MAX,
    )
    .await?;

    start_gateway_turn(&test).await?;
    let event = wait_for_event(&test.codex, |event| {
        matches!(
            event,
            EventMsg::Error(_) | EventMsg::StreamError(_) | EventMsg::TurnComplete(_)
        )
    })
    .await;
    let EventMsg::Error(error) = event else {
        anyhow::bail!("expected a terminal gateway auth error, received {event:?}");
    };
    assert_eq!(
        error.message,
        "Primary auth already sets the x-inference-auth header."
    );
    server.verify().await;
    Ok(())
}

#[tokio::test]
async fn gateway_token_failure_blocks_sampling() -> Result<()> {
    sample_with_gateway(
        "requires_openai_auth = true",
        "delivery = { kind = 'header', name = 'x-gateway-auth' }",
        CodexAuth::from_api_key("provider-token"),
        &[],
        Some("Gateway OAuth authentication failed; check the gateway configuration and credential store."),
    ).await
}

#[tokio::test]
async fn omitted_delivery_sends_only_gateway_auth_even_when_signed_in() -> Result<()> {
    sample_with_gateway(
        "requires_openai_auth = false",
        "",
        CodexAuth::create_dummy_chatgpt_auth_for_testing(),
        &[("authorization", "Bearer gateway-token")],
        /*expected_error*/ None,
    )
    .await
}

async fn sample_with_gateway(
    provider_settings: &str,
    gateway_settings: &str,
    primary_auth: CodexAuth,
    expected_headers: &[(&str, &str)],
    expected_error: Option<&str>,
) -> Result<()> {
    let server = MockServer::start().await;
    let response = if expected_error.is_none() {
        Some(
            responses::mount_sse_once(
                &server,
                responses::sse(vec![
                    responses::ev_response_created("gateway-response"),
                    responses::ev_completed("gateway-response"),
                ]),
            )
            .await,
        )
    } else {
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(
                ResponseTemplate::new(500).set_body_json(json!({"error": "server_error"})),
            )
            .mount(&server)
            .await;
        None
    };
    let expires_at = if expected_error.is_some() {
        0
    } else {
        i64::MAX
    };
    let test = gateway_codex(
        &server,
        provider_settings,
        gateway_settings,
        primary_auth,
        expires_at,
    )
    .await?;
    assert_eq!(run_gateway_turn(&test).await?.as_deref(), expected_error);
    if let Some(response) = response {
        let request = response.single_request();
        for name in [
            "authorization",
            "x-gateway-auth",
            "x-inference-auth",
            "cookie",
            "chatgpt-account-id",
        ] {
            let expected = expected_headers
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| *value);
            assert_eq!(
                request.header(name).as_deref(),
                expected,
                "{gateway_settings}: {name}"
            );
        }
    } else {
        let requests = server
            .received_requests()
            .await
            .expect("recorded gateway requests");
        assert!(!requests.is_empty());
        assert!(
            requests
                .iter()
                .all(|request| request.url.path() == "/token")
        );
    }
    Ok(())
}

pub(super) async fn gateway_codex(
    server: &MockServer,
    provider_settings: &str,
    gateway_settings: &str,
    primary_auth: CodexAuth,
    expires_at: i64,
) -> Result<TestCodex> {
    let home = Arc::new(TempDir::new()?);
    let provider: ModelProviderInfo = toml::from_str(&format!(
        r#"
name = "gateway"
base_url = "{base}/v1"
{provider_settings}
[gateway_oauth]
authorization_url = "{base}/authorize"
token_url = "{base}/token"
client_id = "client"
{gateway_settings}
"#,
        base = server.uri()
    ))?;
    let primary = AuthManager::from_auth_for_testing_with_home(
        primary_auth.clone(),
        home.path().to_path_buf(),
    );
    let _gateway = seed_gateway_auth(
        &provider,
        &primary,
        json!({"access_token": "gateway-token", "refresh_token": "refresh-token", "expires_at": expires_at}),
    );
    test_codex()
        .with_home(home)
        .with_auth(primary_auth)
        .with_config(move |config| {
            config.model_provider = provider;
        })
        .build_with_auto_env(server)
        .await
}

async fn start_gateway_turn(test: &TestCodex) -> Result<()> {
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "hello".into(),
            text_elements: vec![],
        }]))
        .await?;
    Ok(())
}

async fn run_gateway_turn(test: &TestCodex) -> Result<Option<String>> {
    start_gateway_turn(test).await?;
    let mut error_message = None;
    wait_for_event(&test.codex, |event| {
        if let EventMsg::Error(error) = event {
            error_message = Some(error.message.clone());
        }
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    Ok(error_message)
}

#[tokio::test]
async fn configured_gateway_http_initialization_fails_closed() -> Result<()> {
    const CHILD_ENV: &str = "CODEX_TEST_GATEWAY_INVALID_CA_CHILD";
    if std::env::var_os(CHILD_ENV).is_none() {
        let home = TempDir::new()?;
        let invalid_ca = home.path().join("invalid-ca.pem");
        std::fs::write(&invalid_ca, "not a PEM certificate")?;
        let output = std::process::Command::new(std::env::current_exe()?)
            .arg("--exact")
            .arg("suite::gateway_auth::configured_gateway_http_initialization_fails_closed")
            .arg("--nocapture")
            .env(CHILD_ENV, "1")
            .env("CODEX_CA_CERTIFICATE", invalid_ca)
            .output()?;
        assert!(
            output.status.success(),
            "gateway setup subprocess failed: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return Ok(());
    }

    let home = TempDir::new()?;
    // An invalid custom CA must not introduce a gateway dependency when none is configured.
    let config = ConfigBuilder::default()
        .loader_overrides(LoaderOverrides::without_managed_config_for_tests())
        .codex_home(home.path().to_path_buf())
        .build()
        .await?;
    let primary =
        AuthManager::shared_from_config(&config, /*enable_codex_api_key_env*/ false).await?;
    create_model_provider(config.model_provider, Some(primary))
        .api_auth()
        .await?;
    std::fs::write(
        home.path().join("config.toml"),
        r#"
model_provider = "gateway"
[features]
respect_system_proxy = true
[model_providers.gateway]
name = "Gateway"
base_url = "http://127.0.0.1:9/v1"
[model_providers.gateway.gateway_oauth]
authorization_url = "http://127.0.0.1:9/authorize"
token_url = "http://127.0.0.1:9/token"
client_id = "client"
delivery = { kind = "header", name = "x-gateway-auth" }
"#,
    )?;
    let config = ConfigBuilder::default()
        .loader_overrides(LoaderOverrides::without_managed_config_for_tests())
        .codex_home(home.path().to_path_buf())
        .build()
        .await?;
    let primary =
        AuthManager::shared_from_config(&config, /*enable_codex_api_key_env*/ false).await?;
    let provider = create_model_provider(config.model_provider.clone(), Some(primary));
    let error = provider.api_auth().await.err().unwrap();
    assert_eq!(
        error.to_string(),
        "failed to create provider OAuth HTTP client"
    );
    let error = provider
        .api_auth_for_scope(ProviderAuthScope {
            agent_identity_policy: AgentIdentityAuthPolicy::JwtOnly,
            session_source: SessionSource::Cli,
            agent_identity_session_fallback: AgentIdentitySessionFallback::default(),
        })
        .await
        .err()
        .unwrap();
    assert_eq!(
        error.to_string(),
        "failed to create provider OAuth HTTP client"
    );
    let contents = std::fs::read_to_string(home.path().join("config.toml"))?;
    std::fs::write(
        home.path().join("config.toml"),
        contents.replace("client_id = \"client\"", "client_id = \"\""),
    )?;
    let error = ConfigBuilder::default()
        .loader_overrides(LoaderOverrides::without_managed_config_for_tests())
        .codex_home(home.path().to_path_buf())
        .build()
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("gateway_oauth requires a nonempty client_id")
    );
    Ok(())
}
