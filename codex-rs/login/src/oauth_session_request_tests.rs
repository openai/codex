//! Request credentials retain their grant identity through unauthorized recovery.

use super::*;
use crate::AuthManager;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn logout_of_either_gateway_invalidates_queued_work() {
    let server = MockServer::start().await;
    let (gateway, upstream, _home) = two_sign_ins(&server);
    let account = AuthManager::from_optional_auth_for_testing(/*auth*/ None);

    for signing_out in [&gateway, &upstream] {
        save_token(&gateway, "company", /*refresh_token*/ None, i64::MAX);
        save_token(&upstream, "model", /*refresh_token*/ None, i64::MAX);
        let (_, company) = gateway.resolve_bound_access_token().await.unwrap();
        let (_, inference) = upstream.resolve_bound_access_token().await.unwrap();
        let queued = account.auth_owner().with_oauth([company, inference].into());
        assert!(queued.is_current());

        assert!(signing_out.logout().await.unwrap());
        tokio::time::timeout(Duration::from_secs(/*secs*/ 2), queued.changed())
            .await
            .expect("logout should wake the pending request");
        assert!(!queued.is_current());
    }
}

#[tokio::test]
async fn request_refresh_retry_keeps_the_same_sign_in() {
    let server = MockServer::start().await;
    let (manager, _home) = client(config(&server), Arc::new(MockKeyringStore::default()));
    manager
        .save_token(&StoredToken {
            access_token: "rejected".into(),
            authorization_id: Some("grant".into()),
            refresh_token: Some("refresh".into()),
            expires_at: Some(Utc::now().timestamp() + 3_600),
        })
        .unwrap();
    let mut request = manager.begin_request();
    assert_eq!(
        request.credentials().await.unwrap().access_token,
        "rejected"
    );
    let queued = AuthManager::from_optional_auth_for_testing(/*auth*/ None)
        .auth_owner()
        .with_oauth([manager.binding()].into());
    assert!(request.reject_credentials());
    Mock::given(method("POST"))
        .and(path("/token"))
        .and(body_string_contains("refresh_token=refresh"))
        .respond_with(ResponseTemplate::new(503))
        .expect(1)
        .mount(&server)
        .await;
    assert!(request.credentials().await.is_err());
    server.verify().await;
    server.reset().await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .and(body_string_contains("refresh_token=refresh"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "access_token": "replacement",
            "token_type": "Bearer",
            "expires_in": 3600
        })))
        .expect(1)
        .mount(&server)
        .await;
    let credentials = request.credentials().await.unwrap();
    assert_eq!(
        (credentials.access_token, credentials.authorization_id),
        ("replacement".into(), Some("grant".into()))
    );
    assert_eq!(manager.authorization_id().await.unwrap(), "grant");
    assert!(queued.is_current());
    // Ordinary transport retries reuse the refreshed token without another exchange.
    assert_eq!(
        request.credentials().await.unwrap().access_token,
        "replacement"
    );
}
