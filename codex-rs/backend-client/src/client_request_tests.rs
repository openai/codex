use std::io::BufRead;
use std::io::Write;
use std::net::TcpListener;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use codex_http_client::HttpClientFactory;
use codex_http_client::OutboundProxyPolicy;
use codex_http_client::cache_system_proxy_route_for_test;
use pretty_assertions::assert_eq;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::ResponseTemplate;
use wiremock::matchers::body_json;
use wiremock::matchers::header;
use wiremock::matchers::method;
use wiremock::matchers::path;

use super::*;

#[tokio::test]
async fn transcribe_audio_posts_multipart_file_and_returns_text() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/backend-api/transcribe"))
        .and(header("authorization", "Bearer test-token"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"text": "Hello there."})),
        )
        .expect(1)
        .mount(&server)
        .await;
    let client = Client::new(
        format!("{}/backend-api", server.uri()),
        HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
    )
    .with_bearer_token("test-token".to_string())
    .unwrap();

    let audio = b"\0\xff\x80\r\n";
    let text = client.transcribe_audio("audio/mp4", audio).await.unwrap();
    assert_eq!(text, "Hello there.");

    let request = server.received_requests().await.unwrap().pop().unwrap();
    let boundary = request.headers[CONTENT_TYPE]
        .to_str()
        .unwrap()
        .strip_prefix("multipart/form-data; boundary=")
        .unwrap();
    let expected_body = [
        format!("--{boundary}\r\n").as_bytes(),
        b"Content-Disposition: form-data; name=\"file\"; filename=\"audio.m4a\"\r\n",
        b"Content-Type: audio/mp4\r\n\r\n",
        audio,
        format!("\r\n--{boundary}--\r\n").as_bytes(),
    ]
    .concat();
    assert_eq!(request.body, expected_body);
}

#[tokio::test]
async fn statsig_bootstrap_uses_chatgpt_auth_and_unwraps_evaluations() -> Result<()> {
    let server = MockServer::start().await;
    let claims = r#"{"https://api.openai.com/auth":{"chatgpt_account_is_fedramp":true}}"#;
    let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims);
    let token = format!("e30.{encoded}.sig");
    let payload = r#"{"feature_gates":{}}"#;
    Mock::given(method("POST"))
        .and(path("/backend-api/wham/statsig/bootstrap"))
        .and(header("authorization", format!("Bearer {token}")))
        .and(header("chatgpt-account-id", "test-account"))
        .and(header("x-openai-fedramp", "true"))
        .and(body_json(serde_json::json!({
            "target_app": "PUBLIC-EVERYTHING-LEAKS-codex-cli",
            "stable_id": "test-install",
            "app_version": "1.0",
            "locale": "en-US",
            "system_name": "test-os",
            "system_version": "1",
            "window_type": "cli",
            "brand_name": "codex"
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "statsigPayload": payload
        })))
        .expect(1)
        .mount(&server)
        .await;
    let client = Client::new_without_redirects(
        format!("{}/backend-api", server.uri()),
        HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
    )
    .with_bearer_token(token)?
    .with_chatgpt_account_id("test-account");
    let values = client
        .statsig_bootstrap(&crate::StatsigBootstrapContext {
            target_app: "PUBLIC-EVERYTHING-LEAKS-codex-cli",
            stable_id: "test-install".into(),
            app_version: "1.0".into(),
            locale: Some("en-US".into()),
            system_name: "test-os".into(),
            system_version: "1".into(),
            window_type: "cli",
            brand_name: "codex",
        })
        .await?;
    assert_eq!(values, payload);
    let refreshed = client.with_bearer_token("test-token".into())?;
    assert!(!refreshed.headers().await?.contains_key("x-openai-fedramp"));
    Ok(())
}

#[test]
fn only_chatgpt_requests_validate_fedramp_claims() {
    let claims = r#"{"https://api.openai.com/auth":{"chatgpt_account_is_fedramp":"invalid"}}"#;
    let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims);
    let token = format!("e30.{encoded}.sig");
    let http = HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault);
    let chatgpt = Client::new("https://chatgpt.com", http.clone());
    let custom = Client::for_config_endpoint("https://config.example.com", http);
    assert!(chatgpt.with_bearer_token(token.clone()).is_err());
    assert!(custom.with_bearer_token(token).is_ok());
}

#[tokio::test]
async fn thread_delete_request_requires_explicit_acknowledgment() -> Result<()> {
    let thread_id = ThreadId::new();
    for status in [204, 200, 307, 422, 503] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/backend-api/codex/analytics-events/events"))
            .and(header("authorization", "Bearer test-token"))
            .and(header("chatgpt-account-id", "test-account"))
            .and(body_json(serde_json::json!({
                "events": [{
                    "event_type": "codex_local_thread_delete_event",
                    "event_params": {
                        "thread_id": thread_id.to_string(),
                        "user_id": "user-test",
                        "account_id": "test-account",
                    }
                }]
            })))
            .respond_with(ResponseTemplate::new(status))
            .expect(1)
            .mount(&server)
            .await;
        let client = Client::new_without_redirects(
            format!("{}/backend-api", server.uri()),
            HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
        )
        .with_bearer_token("test-token".into())?
        .with_chatgpt_account_id("test-account");
        let expected = match status {
            204 => Ok(()),
            other => Err(DeleteRequestError::UnexpectedStatus(StatusCode::from_u16(
                other,
            )?)),
        };
        assert_eq!(
            client
                .record_local_thread_delete_requests(&[thread_id], "user-test", "test-account")
                .await,
            expected,
            "HTTP {status}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn client_preserves_supplied_factory_and_typed_policy_denial() {
    let controller = codex_http_client::NetworkPolicyController::default();
    let client = Client::new(
        "https://example.test",
        HttpClientFactory::new(OutboundProxyPolicy::RespectSystemProxy)
            .with_network_policy(controller.policy()),
    );
    assert_eq!(
        client.http.outbound_proxy_policy(),
        OutboundProxyPolicy::RespectSystemProxy
    );
    let denied = client.get_config_bundle().await;
    assert!(matches!(denied, Err(RequestError::Policy(_))));
}

const BLOCKED_ORIGIN: &str = "http://127.0.0.1:0";

fn run_without_environment_proxies(test_name: &str) -> bool {
    const CHILD: &str = "CODEX_BOOTSTRAP_PROXY_TEST_CHILD";
    if std::env::var_os(CHILD).is_some() {
        return false;
    }
    let mut command = Command::new(std::env::current_exe().expect("test executable"));
    command.arg("--exact").arg(test_name).env(CHILD, "1");
    for key in [
        "HTTP_PROXY",
        "http_proxy",
        "HTTPS_PROXY",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
        "NO_PROXY",
        "no_proxy",
    ] {
        command.env_remove(key);
    }
    let output = command.output().expect("run isolated proxy test");
    assert!(
        output.status.success(),
        "{test_name} failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    true
}

fn fallback_client(base_url: &str) -> Client {
    Client::new(
        base_url,
        HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault).with_system_proxy_fallback(),
    )
    .with_auth_provider(Arc::new(codex_model_provider::BearerAuthProvider::new(
        "bootstrap-token".to_string(),
    )))
    .unwrap()
    .with_chatgpt_account_id("workspace-123")
    .with_user_agent("bootstrap-test")
}

#[tokio::test]
async fn bootstrap_gets_resolve_each_fallback_destination_and_preserve_headers() {
    if run_without_environment_proxies(
        "client::request_tests::bootstrap_gets_resolve_each_fallback_destination_and_preserve_headers",
    ) {
        return;
    }
    for (base_suffix, api_prefix) in [("", "/api/codex"), ("/backend-api", "/wham")] {
        let bundle_proxy = MockServer::start().await;
        let accounts_proxy = MockServer::start().await;
        let base_url = format!("{BLOCKED_ORIGIN}{base_suffix}");
        let client = fallback_client(&base_url);
        for (endpoint, proxy) in [
            ("config/bundle", &bundle_proxy),
            ("accounts/check", &accounts_proxy),
        ] {
            let endpoint_path = format!("{base_suffix}{api_prefix}/{endpoint}");
            cache_system_proxy_route_for_test(
                &format!("{base_url}{api_prefix}/{endpoint}"),
                proxy.uri(),
            );
            Mock::given(method("GET"))
                .and(path(endpoint_path))
                .and(header("authorization", "Bearer bootstrap-token"))
                .and(header("chatgpt-account-id", "workspace-123"))
                .and(header("user-agent", "bootstrap-test"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
                .expect(1)
                .mount(proxy)
                .await;
        }
        client.get_config_bundle().await.expect("cloud bundle");
        client.get_accounts_check().await.expect("accounts check");
        bundle_proxy.verify().await;
        accounts_proxy.verify().await;
    }
}

#[tokio::test]
async fn bootstrap_gets_keep_default_responses_without_proxy_retry() {
    if run_without_environment_proxies(
        "client::request_tests::bootstrap_gets_keep_default_responses_without_proxy_retry",
    ) {
        return;
    }
    for status in [200, 401, 403, 407, 429, 503] {
        let issuer = MockServer::start().await;
        let proxy = MockServer::start().await;
        for endpoint in ["config/bundle", "accounts/check"] {
            cache_system_proxy_route_for_test(
                &format!("{}/api/codex/{endpoint}", issuer.uri()),
                proxy.uri(),
            );
        }
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(status).set_body_json(serde_json::json!({})))
            .expect(2)
            .mount(&issuer)
            .await;
        let client = fallback_client(&issuer.uri());
        let bundle = client.get_config_bundle().await;
        let accounts = client.get_accounts_check().await;
        if status == 200 {
            bundle.expect("default cloud route succeeds");
            accounts.expect("default accounts route succeeds");
        } else {
            assert_eq!(
                [
                    bundle.expect_err("cloud status error").status(),
                    accounts.expect_err("accounts status error").status(),
                ],
                [Some(http::StatusCode::from_u16(status).expect("valid test status")); 2]
            );
        }
        issuer.verify().await;
        assert_eq!(proxy.received_requests().await.unwrap_or_default().len(), 0);
    }
}

#[tokio::test]
async fn bootstrap_gets_honor_disabled_fallback() {
    if run_without_environment_proxies(
        "client::request_tests::bootstrap_gets_honor_disabled_fallback",
    ) {
        return;
    }
    let proxy = MockServer::start().await;
    let base_url = BLOCKED_ORIGIN;
    for endpoint in ["config/bundle", "accounts/check"] {
        cache_system_proxy_route_for_test(&format!("{base_url}/api/codex/{endpoint}"), proxy.uri());
    }
    let client = Client::new(
        base_url,
        HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
    );
    assert!(client.get_config_bundle().await.is_err());
    assert!(client.get_accounts_check().await.is_err());
    assert_eq!(proxy.received_requests().await.unwrap_or_default().len(), 0);
}

#[tokio::test]
async fn bootstrap_gets_preserve_network_policy_with_fallback_enabled() {
    let issuer = MockServer::start().await;
    let proxy = MockServer::start().await;
    for endpoint in ["config/bundle", "accounts/check"] {
        cache_system_proxy_route_for_test(
            &format!("{}/api/codex/{endpoint}", issuer.uri()),
            proxy.uri(),
        );
    }
    let controller = codex_http_client::NetworkPolicyController::default();
    let client = Client::new(
        issuer.uri(),
        HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault)
            .with_system_proxy_fallback()
            .with_network_policy(controller.policy()),
    );
    assert!(matches!(
        client.get_config_bundle().await,
        Err(RequestError::Policy(_))
    ));
    assert!(matches!(
        client.get_accounts_check().await,
        Err(RequestError::Policy(_))
    ));
    assert_eq!(
        issuer.received_requests().await.unwrap_or_default().len(),
        0
    );
    assert_eq!(proxy.received_requests().await.unwrap_or_default().len(), 0);
}

#[tokio::test]
async fn bootstrap_gets_retry_post_connect_failure_with_system_proxy() {
    if run_without_environment_proxies(
        "client::request_tests::bootstrap_gets_retry_post_connect_failure_with_system_proxy",
    ) {
        return;
    }
    for endpoint in ["accounts/check", "config/bundle"] {
        let issuer = TcpListener::bind(("127.0.0.1", 0)).expect("bind dropping issuer");
        let issuer_url = format!("http://{}", issuer.local_addr().expect("issuer address"));
        let issuer_thread = std::thread::spawn(move || {
            let (stream, _) = issuer.accept().expect("accept bootstrap GET");
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .expect("set read timeout");
            let mut reader = std::io::BufReader::new(&stream);
            let mut lines = Vec::new();
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).expect("read request headers");
                if line == "\r\n" || line.is_empty() {
                    break;
                }
                lines.push(line);
            }
            stream
                .shutdown(std::net::Shutdown::Both)
                .expect("drop connection before response headers");
            lines
        });
        let proxy = MockServer::start().await;
        let endpoint_path = format!("/api/codex/{endpoint}");
        cache_system_proxy_route_for_test(&format!("{issuer_url}{endpoint_path}"), proxy.uri());
        Mock::given(method("GET"))
            .and(path(&endpoint_path))
            .and(header("authorization", "Bearer bootstrap-token"))
            .and(header("chatgpt-account-id", "workspace-123"))
            .and(header("user-agent", "bootstrap-test"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .expect(1)
            .mount(&proxy)
            .await;
        let client = fallback_client(&issuer_url);
        let result = client
            .exec_bootstrap_get(&format!("{issuer_url}{endpoint_path}"))
            .await;
        let requests = issuer_thread.join().expect("dropping issuer finishes");
        assert_eq!(requests[0], format!("GET {endpoint_path} HTTP/1.1\r\n"));
        assert_eq!(
            result.expect("retry the idempotent bootstrap GET through the permitted system route"),
            ("{}".to_string(), "application/json".to_string())
        );
        proxy.verify().await;
    }
}

#[tokio::test]
async fn bootstrap_get_recovers_from_stalled_body_before_cloud_startup_timeout() {
    if run_without_environment_proxies(
        "client::request_tests::bootstrap_get_recovers_from_stalled_body_before_cloud_startup_timeout",
    ) {
        return;
    }
    let issuer = TcpListener::bind(("127.0.0.1", 0)).expect("bind stalled issuer");
    let issuer_url = format!("http://{}", issuer.local_addr().expect("issuer address"));
    let (finish, finished) = std::sync::mpsc::channel();
    let issuer_thread = std::thread::spawn(move || {
        let (mut stream, _) = issuer.accept().expect("accept bootstrap GET");
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .expect("set read timeout");
        let mut request = String::new();
        std::io::BufReader::new(&stream)
            .read_line(&mut request)
            .expect("read request line");
        stream
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{",
            )
            .expect("send headers and incomplete body");
        finished
            .recv_timeout(Duration::from_secs(20))
            .expect("proxy request finishes while issuer body is pending");
    });
    let proxy = MockServer::start().await;
    cache_system_proxy_route_for_test(
        &format!("{issuer_url}/api/codex/config/bundle"),
        proxy.uri(),
    );
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .expect(1)
        .mount(&proxy)
        .await;
    let result = tokio::time::timeout(
        Duration::from_secs(15),
        fallback_client(&issuer_url).get_config_bundle(),
    )
    .await;
    finish.send(()).expect("release stalled issuer");
    issuer_thread.join().expect("issuer finishes");
    result
        .expect("proxy retry must fit inside the cloud startup budget")
        .expect("cloud bundle via proxy");
    proxy.verify().await;
}

#[tokio::test]
async fn identity_header_errors_preserve_credential_recovery() {
    for (code, recoverable) in [
        ("invalid_agent_instance_assertion", false),
        ("token_expired", true),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/codex/accounts/check"))
            .respond_with(
                ResponseTemplate::new(401)
                    .insert_header(
                        "x-error-json",
                        base64::engine::general_purpose::STANDARD
                            .encode(serde_json::json!({"error": {"code": code}}).to_string()),
                    )
                    .set_body_json(serde_json::json!({"detail": "Unauthorized"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = Client::new(
            server.uri(),
            HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
        );
        let error = client.get_accounts_check().await.unwrap_err();
        assert_eq!(error.status(), Some(StatusCode::UNAUTHORIZED));
        assert_eq!(error.is_unauthorized(), recoverable, "{code}");
        server.verify().await;
    }
}
