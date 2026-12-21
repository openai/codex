//! Explicit browser login shares credentials with request consumers and remains cancellable.

use super::*;
use crate::OAuthSessionError;
use crate::OAuthSessionStatus;
use pretty_assertions::assert_eq;
use tokio::sync::Notify;

#[tokio::test]
async fn startup_only_prompts_when_refresh_requires_login() {
    for (status, response, prompt) in [
        (
            200,
            json!({"access_token": "renewed", "expires_in": 3600}),
            false,
        ),
        (400, json!({"error": "invalid_grant"}), true),
        (503, json!({"error": "temporarily_unavailable"}), false),
    ] {
        let server = MockServer::start().await;
        Mock::given(path("/token"))
            .and(body_string_contains("grant_type=refresh_token"))
            .respond_with(ResponseTemplate::new(status).set_body_json(response))
            .expect(1)
            .mount(&server)
            .await;
        let (manager, _home) = client(config(&server), Default::default());
        manager
            .save_token(&StoredToken {
                authorization_id: Some("grant".into()),
                access_token: "expired".into(),
                refresh_token: Some("refresh".into()),
                expires_at: Some(0),
            })
            .unwrap();

        assert!(manager.start_login_if_missing().await.unwrap().is_none());
        let attempt = manager.start_reauth_if_required().await.unwrap();
        assert_eq!(attempt.is_some(), prompt, "HTTP {status}");
        let saved = manager.load_token().unwrap().unwrap();
        assert_eq!(
            saved.access_token,
            if status == 200 { "renewed" } else { "expired" }
        );
    }
}

#[tokio::test]
async fn startup_retries_saving_a_short_lived_token_without_refreshing_twice() {
    let server = MockServer::start().await;
    let keyring = Arc::new(MockKeyringStore::default());
    let (manager, home) = client(config(&server), keyring.clone());
    save_token(&manager, "old", Some("refresh"), /*expires_at*/ 0);
    let account = codex_secrets::compute_keyring_account(
        home.path(),
        codex_secrets::LocalSecretsNamespace::GatewayOAuth,
    );
    Mock::given(path("/token"))
        .respond_with(move |_: &wiremock::Request| {
            keyring.set_error(
                &account,
                keyring::Error::Invalid("save".into(), "failed".into()),
            );
            ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "short", "refresh_token": "rotated", "expires_in": 1
            }))
        })
        .expect(1)
        .mount(&server)
        .await;

    assert!(manager.start_reauth_if_required().await.unwrap().is_none());
    let saved = manager.load_token().unwrap().unwrap();
    assert_eq!(saved.refresh_token.as_deref(), Some("rotated"));
}

#[tokio::test]
async fn logout_removes_saved_and_cached_credentials() {
    let server = MockServer::start().await;
    let keyring = Arc::new(MockKeyringStore::default());
    let (manager, home) = client(config(&server), keyring.clone());
    let manager = manager.without_interactive_login();
    // The callback port can differ between clients that share a saved grant.
    let other_client = OAuthSessionManager::new(
        OAuthSessionConfig {
            redirect_port: Some(1456),
            ..config(&server)
        },
        home.path().to_path_buf(),
        transport_default_auth_route_config().http_client_factory(),
        keyring,
    )
    .unwrap()
    .without_interactive_login();
    save_token(
        &manager,
        "access",
        Some("refresh"),
        Utc::now().timestamp() + 3600,
    );
    for client in [&manager, &other_client] {
        assert_eq!(client.resolve_access_token().await.unwrap(), "access");
    }
    assert_eq!(
        manager.status().await.unwrap(),
        OAuthSessionStatus::Succeeded
    );

    let mut events = manager.state.status_tx.subscribe();
    assert!(manager.logout().await.unwrap());
    let change = events.try_recv().unwrap();
    assert_eq!(change.status, OAuthSessionStatus::NotReady);
    assert!(other_client.shares_credentials_with(&change.config));
    assert!(!other_client.shares_credentials_with(&OAuthSessionConfig {
        credentials_store: codex_model_provider_info::OAuthCredentialsStore::File,
        ..change.config
    }));

    // Managers in this runtime share the credential even with different callback ports.
    let error = other_client.resolve_access_token().await.unwrap_err();
    assert_eq!(
        error
            .get_ref()
            .and_then(|error| error.downcast_ref::<OAuthSessionError>()),
        Some(&OAuthSessionError::LoginRequired),
    );

    assert!(manager.load_token().unwrap().is_none());
    assert_eq!(
        manager.status().await.unwrap(),
        OAuthSessionStatus::NotReady
    );
    assert_eq!(
        manager.resolve_access_token().await.unwrap_err().kind(),
        std::io::ErrorKind::PermissionDenied,
    );
    assert!(!manager.logout().await.unwrap());
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn external_logout_is_observed_on_refresh() -> std::io::Result<()> {
    let (manager, _home) = client(
        OAuthSessionConfig {
            credentials_store: codex_model_provider_info::OAuthCredentialsStore::File,
            ..loopback_config()
        },
        Arc::new(MockKeyringStore::default()),
    );
    save_token(&manager, "cached", Some("refresh"), i64::MAX);
    let (token, binding) = manager.resolve_bound_access_token().await?;
    // Simulate a separate process deleting only the saved grant.
    assert!(manager.state.storage.delete(&manager.credential_id())?);
    assert_eq!(manager.resolve_access_token().await?, token);
    assert!(binding.is_current());

    let error = manager.refresh_access_token(&token).await.unwrap_err();
    assert!(super::super::login_required(&error));
    assert!(!binding.is_current());
    assert!(manager.load_token()?.is_none());
    Ok(())
}

#[tokio::test]
async fn status_subscriptions_survive_gateway_changes_and_are_isolated_by_home() {
    let server = MockServer::start().await;
    let home = tempfile::tempdir().unwrap();
    let runtime = crate::AuthRuntimeConfig {
        codex_home: home.path().to_path_buf(),
        auth_route_config: transport_default_auth_route_config(),
    };
    // Subscribe before any manager exists, as app-server does without gateway configuration.
    let mut events = crate::subscribe_oauth_session_status(&runtime);
    crate::OAuthLoginControl::for_runtime(&runtime).require_explicit_login();
    let keyring = Arc::new(MockKeyringStore::default());
    let (other_manager, _other_home) = client(config(&server), keyring.clone());
    other_manager.resolve_access_token().await.unwrap_err();
    assert!(matches!(
        events.try_recv(),
        Err(tokio::sync::broadcast::error::TryRecvError::Empty)
    ));

    for client_id in ["first-gateway", "replacement-gateway"] {
        let mut gateway = config(&server);
        gateway.client_id = client_id.to_string();
        let manager = OAuthSessionManager::new(
            gateway.clone(),
            home.path().to_path_buf(),
            runtime.auth_route_config.http_client_factory(),
            keyring.clone(),
        )
        .unwrap();
        manager.resolve_access_token().await.unwrap_err();
        let event = tokio::time::timeout(Duration::from_secs(/*secs*/ 2), events.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (event.config, event.status),
            (gateway, OAuthSessionStatus::NotReady)
        );
        // The next gateway must reach the same subscriber after the last manager is dropped.
        drop(manager);
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn cancel_releases_callback_while_reads_and_requests_stay_responsive() {
    let server = MockServer::start().await;
    let (manager, _home) = client(config(&server), Arc::new(MockKeyringStore::default()));
    let observer = manager.clone();
    let mut events = manager.state.status_tx.subscribe();
    let cancel = Notify::new();
    let (url_tx, url_rx) = tokio::sync::oneshot::channel();
    let login = manager.login_with_browser(cancel.notified(), |url| {
        let redirect = url
            .query_pairs()
            .find(|(key, _)| key == "redirect_uri")
            .unwrap()
            .1
            .into_owned();
        url_tx.send(url::Url::parse(&redirect).unwrap()).unwrap();
    });
    let check = async {
        let callback = url_rx.await.unwrap();
        assert_eq!(
            observer.status().await.unwrap(),
            OAuthSessionStatus::Started
        );
        assert_eq!(
            observer.resolve_access_token().await.unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        cancel.notify_one();
        callback
    };
    let (result, callback) = tokio::join!(login, check);
    assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::Interrupted);
    let failed = OAuthSessionStatus::Failed {
        message: "Gateway sign-in was canceled".to_string(),
    };
    assert_eq!(observer.status().await.unwrap(), failed);
    assert_eq!(
        events.recv().await.unwrap().status,
        OAuthSessionStatus::Started
    );
    assert_eq!(events.recv().await.unwrap().status, failed);
    tokio::time::timeout(Duration::from_secs(/*secs*/ 2), async {
        loop {
            if let Ok(listener) = TcpListener::bind(("127.0.0.1", callback.port().unwrap())) {
                break listener;
            }
            tokio::time::sleep(Duration::from_millis(/*millis*/ 10)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn credential_read_failure_finishes_login_status() {
    let server = MockServer::start().await;
    let (manager, home) = client(config(&server), Arc::new(MockKeyringStore::default()));
    let path = home.path().join("secrets/gateway_oauth.age");
    std::fs::create_dir_all(&path).unwrap();
    let mut events = manager.state.status_tx.subscribe();
    let error = manager
        .login_with_browser(std::future::pending(), |_| panic!("unexpected browser"))
        .await
        .unwrap_err();
    let message = "Gateway sign-in failed; check the gateway configuration and credential store.";
    assert_eq!(error.to_string(), message);
    assert_eq!(
        events.try_recv().unwrap().status,
        OAuthSessionStatus::Started
    );
    let failed = OAuthSessionStatus::Failed {
        message: message.into(),
    };
    assert_eq!(events.try_recv().unwrap().status, failed);
    std::fs::remove_dir(&path).unwrap();
    assert_eq!(manager.status().await.unwrap(), failed);
    let cancel = Notify::new();
    let error = manager
        .login_with_browser(cancel.notified(), |_| cancel.notify_one())
        .await
        .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::Interrupted);
}

#[tokio::test]
async fn rejected_credentials_stay_not_ready_until_replaced() {
    let server = MockServer::start().await;
    let keyring = Arc::new(MockKeyringStore::default());
    let (manager, _home) = client(config(&server), keyring.clone());
    let mut events = manager.state.status_tx.subscribe();
    save_token(
        &manager,
        "rejected",
        Some("revoked-refresh"),
        Utc::now().timestamp() + 3600,
    );
    Mock::given(method("POST"))
        .and(path("/token"))
        .and(body_string_contains("grant_type=refresh_token"))
        .respond_with(
            ResponseTemplate::new(/*s*/ 400).set_body_json(json!({"error": "invalid_grant"})),
        )
        .expect(/*r*/ 1)
        .mount(&server)
        .await;
    assert_eq!(
        manager
            .refresh_access_token("rejected")
            .await
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::PermissionDenied
    );
    assert_eq!(
        manager.status().await.unwrap(),
        OAuthSessionStatus::NotReady
    );
    assert_eq!(
        events.try_recv().unwrap().status,
        OAuthSessionStatus::NotReady
    );
    for _ in 0..2 {
        assert_eq!(
            manager.resolve_access_token().await.unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );
        assert_eq!(
            events.try_recv().unwrap().status,
            OAuthSessionStatus::NotReady
        );
        assert_eq!(
            manager.status().await.unwrap(),
            OAuthSessionStatus::NotReady
        );
        assert!(matches!(
            events.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ));
    }
    // Canceling a new login must not make the previously rejected credential reusable.
    manager
        .login_with_browser(std::future::ready(()), |_| panic!("unexpected browser"))
        .await
        .unwrap_err();
    assert_eq!(
        manager.resolve_access_token().await.unwrap_err().kind(),
        std::io::ErrorKind::PermissionDenied
    );
    save_token(
        &manager,
        "replacement",
        Some("new-refresh"),
        Utc::now().timestamp() + 3600,
    );
    assert_eq!(
        manager.status().await.unwrap(),
        OAuthSessionStatus::Succeeded
    );
    assert_eq!(manager.resolve_access_token().await.unwrap(), "replacement");

    // A rejected token with no refresh token also requires replacement credentials.
    save_token(
        &manager,
        "no-refresh",
        /*refresh_token*/ None,
        Utc::now().timestamp() + 3600,
    );
    assert_eq!(
        manager
            .refresh_access_token("no-refresh")
            .await
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::PermissionDenied
    );
    assert_eq!(
        manager.resolve_access_token().await.unwrap_err().kind(),
        std::io::ErrorKind::PermissionDenied
    );
    Mock::given(method("POST"))
        .and(path("/token"))
        .and(body_string_contains("grant_type=authorization_code"))
        .respond_with(ResponseTemplate::new(/*s*/ 200).set_body_json(json!({
            "access_token": "signed-in", "expires_in": 3600,
        })))
        .expect(/*r*/ 1)
        .mount(&server)
        .await;
    manager
        .login_with_browser(std::future::pending(), complete_browser_authorization)
        .await
        .unwrap();
    let cache_lock = Arc::clone(&manager.session.cached_token).lock_owned().await;
    assert_eq!(
        manager.status().await.unwrap(),
        OAuthSessionStatus::Succeeded
    );
    drop(cache_lock);
    assert_eq!(manager.resolve_access_token().await.unwrap(), "signed-in");
}

#[tokio::test]
async fn dropping_login_clears_in_progress_status() {
    let server = MockServer::start().await;
    let (manager, _home) = client(config(&server), Arc::new(MockKeyringStore::default()));
    let observer = manager.clone();
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let login = tokio::spawn(async move {
        manager
            .login_with_browser(std::future::pending(), |_| {
                let _ = started_tx.send(());
            })
            .await
    });
    started_rx.await.unwrap();
    assert_eq!(
        observer.status().await.unwrap(),
        OAuthSessionStatus::Started
    );
    login.abort();
    assert!(login.await.unwrap_err().is_cancelled());
    assert_eq!(
        observer.status().await.unwrap(),
        OAuthSessionStatus::Failed {
            message: "Gateway sign-in was canceled".to_string()
        }
    );
}

#[tokio::test]
async fn expired_readiness_stays_not_ready_while_refresh_is_blocked() {
    for read_before_refresh in [false, true] {
        let server = MockServer::start().await;
        let (manager, home) = client(config(&server), Arc::new(MockKeyringStore::default()));
        let expired = StoredToken {
            authorization_id: None,
            access_token: "expired".into(),
            refresh_token: Some("refresh".into()),
            expires_at: Some(Utc::now().timestamp() - 1),
        };
        manager.save_token(&expired).unwrap();
        // Seed the last successful observation with a credential that has since expired.
        manager.publish_status(OAuthSessionStatus::Succeeded, Some(&expired));
        let mut events = manager.state.status_tx.subscribe();
        Mock::given(method("POST"))
            .and(path("/token"))
            .and(body_string_contains("grant_type=refresh_token"))
            .respond_with(ResponseTemplate::new(/*s*/ 200).set_body_json(json!({
                "access_token": "renewed", "expires_in": 3600,
            })))
            .expect(/*r*/ 1)
            .mount(&server)
            .await;
        if read_before_refresh {
            assert_eq!(
                manager.status().await.unwrap(),
                OAuthSessionStatus::NotReady
            );
        }
        // Block the real refresh on the cross-process store lock after it takes the cache lock.
        let store_lock = super::super::storage::lock_credentials(home.path())
            .await
            .unwrap();
        let refresh = manager.resolve_access_token();
        tokio::pin!(refresh);
        tokio::select! {
            result = &mut refresh => panic!("refresh unexpectedly completed: {result:?}"),
            ready = tokio::time::timeout(Duration::from_secs(/*secs*/ 5), async {
                while manager.session.cached_token.try_lock().is_ok() {
                    tokio::task::yield_now().await;
                }
            }) => ready.expect("refresh holds cache lock"),
        }
        assert_eq!(
            manager.status().await.unwrap(),
            OAuthSessionStatus::NotReady
        );
        assert_eq!(
            manager.status().await.unwrap(),
            OAuthSessionStatus::NotReady
        );
        assert_eq!(
            events.try_recv().unwrap().status,
            OAuthSessionStatus::NotReady
        );
        assert!(matches!(
            events.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ));
        assert!(server.received_requests().await.unwrap().is_empty());
        drop(store_lock);
        assert_eq!(refresh.await.unwrap(), "renewed");
        // A busy cache must still report a newly refreshed, unexpired credential as usable.
        let cache_lock = Arc::clone(&manager.session.cached_token).lock_owned().await;
        assert_eq!(
            manager.status().await.unwrap(),
            OAuthSessionStatus::Succeeded
        );
        drop(cache_lock);
        assert_eq!(
            events.try_recv().unwrap().status,
            OAuthSessionStatus::Succeeded
        );
        assert_eq!(
            manager.status().await.unwrap(),
            OAuthSessionStatus::Succeeded
        );
    }
}

#[tokio::test]
async fn external_credentials_recover_missing_and_failed_readiness() {
    let server = MockServer::start().await;
    for failed_login in [false, true] {
        let keyring = Arc::new(MockKeyringStore::default());
        let (manager, _home) = client(config(&server), keyring.clone());
        let expected = if failed_login {
            // The failed attempt starts with an existing usable token. It must not immediately
            // look successful again just because that same token is still on disk.
            save_token(
                &manager,
                "old",
                /*refresh_token*/ None,
                Utc::now().timestamp() + 3600,
            );
            assert_eq!(manager.resolve_access_token().await.unwrap(), "old");
            save_token(
                &manager,
                "baseline",
                /*refresh_token*/ None,
                Utc::now().timestamp() + 3600,
            );
            let cancel = Notify::new();
            manager
                .login_with_browser(cancel.notified(), |_| cancel.notify_one())
                .await
                .unwrap_err();
            OAuthSessionStatus::Failed {
                message: "Gateway sign-in was canceled".into(),
            }
        } else {
            manager.resolve_access_token().await.unwrap_err();
            OAuthSessionStatus::NotReady
        };
        assert_eq!(manager.status().await.unwrap(), expected);
        if failed_login {
            // An older cached token must not be mistaken for a new external login.
            assert_eq!(manager.resolve_access_token().await.unwrap(), "baseline");
            assert_eq!(manager.status().await.unwrap(), expected);
        }
        save_token(
            &manager,
            "expired",
            /*refresh_token*/ None,
            Utc::now().timestamp() - 1,
        );
        assert_eq!(manager.status().await.unwrap(), expected);
        save_token(
            &manager,
            "replacement",
            /*refresh_token*/ None,
            Utc::now().timestamp() + 3600,
        );
        if !failed_login {
            // A request may load the replacement before the next readiness read.
            assert_eq!(manager.resolve_access_token().await.unwrap(), "replacement");
        }
        assert_eq!(
            manager.status().await.unwrap(),
            OAuthSessionStatus::Succeeded
        );
        assert_eq!(manager.resolve_access_token().await.unwrap(), "replacement");
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn login_waits_for_background_credentials_and_can_cancel_while_queued() {
    let server = MockServer::start().await;
    let (manager, _home) = client(config(&server), Arc::new(MockKeyringStore::default()));
    for cancel_while_queued in [true, false] {
        // The credential mutex is also held by background resolution and refresh.
        let cache_lock = Arc::clone(&manager.session.cached_token).lock_owned().await;
        let cancel = tokio::sync::Notify::new();
        let (url_tx, mut url_rx) = tokio::sync::oneshot::channel();
        let login = manager.login_with_browser(cancel.notified(), |_| {
            let _ = url_tx.send(());
        });
        tokio::pin!(login);
        tokio::select! {
            biased;
            result = &mut login => panic!("login must wait for credentials: {result:?}"),
            _ = std::future::ready(()) => {}
        }
        assert!(matches!(
            url_rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        let duplicate = manager
            .login_with_browser(std::future::pending(), |_| panic!("duplicate browser"))
            .await
            .unwrap_err();
        assert_eq!(
            duplicate
                .get_ref()
                .and_then(|error| error.downcast_ref::<OAuthSessionError>())
                .copied(),
            Some(OAuthSessionError::LoginInProgress),
        );
        if cancel_while_queued {
            cancel.notify_one();
            let error = tokio::time::timeout(Duration::from_secs(/*secs*/ 2), &mut login)
                .await
                .unwrap()
                .unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::Interrupted);
            assert_eq!(
                manager.status().await.unwrap(),
                OAuthSessionStatus::NotReady
            );
            drop(cache_lock);
        } else {
            drop(cache_lock);
            let check = async {
                url_rx.await.unwrap();
                assert_eq!(manager.status().await.unwrap(), OAuthSessionStatus::Started);
                cancel.notify_one();
            };
            let (result, ()) = tokio::join!(login, check);
            assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::Interrupted);
        }
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn legacy_policy_authorizes_missing_and_rejected_credentials() {
    for reauthorize in [false, true] {
        let server = MockServer::start().await;
        let (manager, _home) = client(config(&server), Arc::new(MockKeyringStore::default()));
        if reauthorize {
            save_token(
                &manager,
                "rejected",
                Some("revoked"),
                Utc::now().timestamp() - 1,
            );
            Mock::given(method("POST"))
                .and(body_string_contains("grant_type=refresh_token"))
                .respond_with(
                    ResponseTemplate::new(/*s*/ 400)
                        .set_body_json(json!({"error": "invalid_grant"})),
                )
                .expect(/*r*/ 1)
                .mount(&server)
                .await;
        }
        Mock::given(method("POST"))
            .and(body_string_contains("grant_type=authorization_code"))
            .respond_with(
                ResponseTemplate::new(/*s*/ 200)
                    .set_body_json(json!({"access_token": "signed-in"})),
            )
            .expect(/*r*/ 1)
            .mount(&server)
            .await;
        assert_eq!(
            manager
                .resolve_with_browser(super::super::RefreshPolicy::WhenExpired, |_| panic!(
                    "explicit mode opened browser"
                ))
                .await
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::PermissionDenied
        );
        manager.control.allow_automatic_login();
        assert_eq!(
            manager
                .clone()
                .without_interactive_login()
                .resolve_with_browser(super::super::RefreshPolicy::WhenExpired, |_| panic!(
                    "background mode opened browser"
                ))
                .await
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::PermissionDenied
        );
        assert_eq!(
            manager
                .resolve_with_browser(
                    super::super::RefreshPolicy::WhenExpired,
                    complete_browser_authorization
                )
                .await
                .unwrap(),
            "signed-in"
        );
        assert_eq!(
            manager.status().await.unwrap(),
            OAuthSessionStatus::Succeeded
        );
    }
}
