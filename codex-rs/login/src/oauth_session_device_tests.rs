//! Exercises the device protocol at its HTTP boundary and the shared credential lifecycle.

use super::*;
use core_test_support::oauth::mount_device_code_grant;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn device_login_presents_prompt_and_persists_grant() {
    let server = MockServer::start().await;
    let _token_request = mount_device_code_grant(&server, approved_device_tokens()).await;
    let (client, _home) = client(device_config(&server), Default::default());
    client
        .save_token(&StoredToken {
            authorization_id: Some("previous-grant".into()),
            access_token: "previous-access".into(),
            refresh_token: None,
            expires_at: None,
        })
        .unwrap();
    let mut shown = None;
    client
        .login_with_device_code(std::future::pending(), |prompt| {
            shown = Some((
                prompt.verification_uri.to_string(),
                prompt.user_code.clone(),
            ));
        })
        .await
        .unwrap();
    assert_eq!(
        shown,
        Some(("https://login.example/device".into(), "ABCD-EFGH".into()))
    );
    let requests = server.received_requests().await.unwrap();
    let challenge = url::form_urlencoded::parse(&requests[0].body).collect::<HashMap<_, _>>();
    assert_eq!(challenge["client_id"], "codex-test");
    assert_eq!(challenge["scope"], "openid gateway.inference");
    let stored = client.load_token().unwrap().unwrap();
    assert_eq!(
        (
            stored.access_token.as_str(),
            stored.refresh_token.as_deref()
        ),
        ("device-access", Some("device-refresh"))
    );
    let sign_in_id = stored.authorization_id.expect("saved sign-in ID");
    assert_ne!(sign_in_id, "previous-grant");
}

#[tokio::test]
async fn rejected_refresh_recovers_after_external_device_login() -> anyhow::Result<()> {
    // Give only this test an SSH terminal, even on machines with a browser.
    if std::env::var_os("SSH_TTY").is_none() {
        let output = codex_utils_process::background_command(std::env::current_exe()?)
            .args(["--exact", std::thread::current().name().unwrap()])
            .env("SSH_TTY", "/dev/pts/0")
            .output()?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return Ok(());
    }

    let server = MockServer::start().await;
    let keyring = Arc::new(MockKeyringStore::default());
    let (manager, home) = client(device_config(&server), keyring.clone());
    manager.control.allow_automatic_login();
    save_token(&manager, "expired", Some("revoked"), /*expires_at*/ 0);
    Mock::given(path("/token"))
        .and(body_string_contains("grant_type=refresh_token"))
        .respond_with(
            ResponseTemplate::new(/*s*/ 400).set_body_json(json!({"error": "invalid_grant"})),
        )
        .expect(/*r*/ 1)
        .mount(&server)
        .await;

    let resolve = || {
        manager.resolve_with_browser(super::super::RefreshPolicy::WhenExpired, |_| {
            panic!("unexpected browser")
        })
    };
    for _ in 0..2 {
        let error = resolve().await.unwrap_err();
        assert_eq!(
            error.get_ref().and_then(|error| error.downcast_ref()),
            Some(&crate::OAuthSessionError::DeviceLoginRequired)
        );
    }

    let _grant = mount_device_code_grant(&server, approved_device_tokens()).await;
    let other_session = OAuthSessionManager::new(
        device_config(&server),
        home.path().to_path_buf(),
        transport_default_auth_route_config().http_client_factory(),
        keyring,
    )?;
    other_session
        .login_with_device_code(std::future::pending(), |_| {})
        .await?;
    assert_eq!(resolve().await?, "device-access");
    Ok(())
}

async fn mount_device_challenge(server: &MockServer, verification_uri: &str, user_code: &str) {
    Mock::given(method("POST"))
        .and(path("/devicecode"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "device_code": "secret-device-code", "user_code": user_code,
            "verification_uri": verification_uri, "expires_in": 60,
        })))
        .expect(1)
        .mount(server)
        .await;
}

#[tokio::test]
async fn device_login_rejects_an_insecure_verification_link_before_showing_the_code() {
    let server = MockServer::start().await;
    mount_device_challenge(&server, "http://sso.example/activate", "ABCD-EFGH").await;
    let (client, _home) = client(device_config(&server), Default::default());
    let error = client
        .login_with_device_code(std::future::pending(), |_| {
            panic!("unsafe verification link was shown")
        })
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "The authorization server returned an invalid device verification URL"
    );
}

#[tokio::test]
async fn device_login_rejects_terminal_controls_before_showing_the_code() {
    let server = MockServer::start().await;
    mount_device_challenge(&server, "https://sso.example/activate", "AB\x1b[2JCD").await;
    let (client, _home) = client(device_config(&server), Default::default());
    let error = client
        .login_with_device_code(std::future::pending(), |_| panic!("unsafe code shown"))
        .await
        .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
}

#[tokio::test]
async fn browser_fallback_requires_an_opt_in_and_an_unsupported_device_grant() {
    let browser: fn(&str) = |url| complete_browser_authorization(&url.parse().unwrap());
    for (status, code, fallback, succeeds) in [
        (400, "unsupported_grant_type", Some(browser), true),
        (400, "unauthorized_client", Some(browser), true),
        (400, "unauthorized_client", None, false),
        (400, "access_denied", Some(browser), false),
        (503, "unsupported_grant_type", Some(browser), false),
    ] {
        let server = MockServer::start().await;
        Mock::given(path("/devicecode"))
            .respond_with(ResponseTemplate::new(status).set_body_json(json!({"error": code})))
            .mount(&server)
            .await;
        Mock::given(body_string_contains("grant_type=authorization_code"))
            .respond_with(approved_device_tokens())
            .expect(u64::from(succeeds))
            .mount(&server)
            .await;
        let (client, _home) = client(device_config(&server), Default::default());
        let attempt = client.start_login_if_missing().await.unwrap().unwrap();
        let result = attempt
            .login_with_device_code(
                std::future::pending(),
                |_| panic!("unexpected code"),
                fallback,
                "sign-in failed",
            )
            .await;
        assert_eq!(result.is_ok(), succeeds, "{code}: {result:?}");
    }
}

#[tokio::test]
async fn device_login_reports_network_policy_denial_for_either_endpoint() {
    let server = MockServer::start().await;
    mount_device_challenge(&server, "https://sso.example/activate", "ABCD-EFGH").await;
    let config = device_config(&server);
    for allowed in [
        config.token_url.as_str(),
        config.device_authorization_url.as_deref().unwrap(),
    ] {
        let policy = codex_http_client::NetworkPolicy::unmanaged()
            .restrict_to_endpoints([url::Url::parse(allowed).unwrap()].into());
        let factory = transport_default_auth_route_config()
            .http_client_factory()
            .clone()
            .with_network_policy(policy);
        let home = tempfile::tempdir().unwrap();
        let client = OAuthSessionManager::new(
            config.clone(),
            home.path().to_path_buf(),
            &factory,
            Arc::new(MockKeyringStore::default()),
        )
        .unwrap();
        let error = client
            .login_with_device_code(std::future::pending(), |_| {
                panic!("code shown for a blocked login")
            })
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            codex_http_client::NetworkPolicyDenied::Destination.to_string()
        );
    }
}

#[tokio::test]
async fn denied_or_expired_codes_explain_why_sign_in_stopped() {
    for (code, expected) in [("access_denied", "denied"), ("expired_token", "expired")] {
        let server = MockServer::start().await;
        let response = ResponseTemplate::new(400)
            .set_body_json(json!({"error": code, "error_description": "secret-device-code"}));
        let _token_request = mount_device_code_grant(&server, response).await;
        let (client, _home) = client(device_config(&server), Default::default());

        let error = client
            .login_with_device_code(std::future::pending(), |_| {})
            .await
            .unwrap_err();
        assert!(error.to_string().contains(expected));
        assert!(!format!("{error:?}").contains("secret-device-code"));
    }
}

#[tokio::test]
async fn device_login_can_be_canceled_while_waiting_for_approval() {
    let server = MockServer::start().await;
    let pending = ResponseTemplate::new(400)
        .set_body_json(json!({"error": "authorization_pending"}))
        .set_delay(Duration::from_secs(30));
    let token_request = mount_device_code_grant(&server, pending).await;
    let keyring = Arc::new(MockKeyringStore::default());
    let (device, home) = client(device_config(&server), keyring.clone());
    let browser = OAuthSessionManager::new(
        config(&server),
        home.path().to_path_buf(),
        transport_default_auth_route_config().http_client_factory(),
        keyring,
    )
    .unwrap();

    let cancel = async {
        token_request.wait_until_satisfied().await;
        let error = browser
            .login_with_browser(std::future::pending(), |_| {
                panic!("unexpected browser prompt")
            })
            .await
            .unwrap_err();
        assert_eq!(
            error.get_ref().and_then(|error| error.downcast_ref()),
            Some(&crate::OAuthSessionError::LoginInProgress),
        );
        // Another Codex process can use the credential store while the user decides.
        let _store = super::super::storage::lock_credentials(home.path())
            .await
            .unwrap();
    };
    let result = tokio::time::timeout(
        Duration::from_secs(15),
        device.login_with_device_code(cancel, |_| {}),
    )
    .await
    .expect("cancel should finish while the issuer is still waiting");
    assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::Interrupted);

    let cancel = tokio::sync::Notify::new();
    let retry = browser
        .login_with_browser(cancel.notified(), |_| cancel.notify_one())
        .await;
    assert_eq!(retry.unwrap_err().kind(), std::io::ErrorKind::Interrupted);
}
