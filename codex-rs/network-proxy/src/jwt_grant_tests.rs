#![cfg(test)]

use super::JwtBearerGrant;
use jsonwebtoken::Algorithm;
use jsonwebtoken::EncodingKey;
use jsonwebtoken::Header;
use pretty_assertions::assert_eq;
use serde_json::json;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use time::OffsetDateTime;
use tokio::sync::Notify;

fn token(subject: &str, expires_at: i64) -> String {
    jsonwebtoken::encode(
        &Header::new(Algorithm::HS256),
        &json!({"iss": "fixture", "aud": "resource", "sub": subject, "exp": expires_at}),
        &EncodingKey::from_secret(&[0x27; 32]),
    )
    .expect("sign fixture JWT")
}

#[tokio::test]
async fn concurrent_redemptions_share_refresh_and_invalidation_withdraws_issued_headers() {
    let now = OffsetDateTime::now_utc().unix_timestamp();
    let fresh = token("first", now + 600);
    let refreshes = Arc::new(AtomicUsize::new(0));
    let grant = JwtBearerGrant::new(&token("first", now - 1), Vec::new(), {
        let fresh = fresh.clone();
        let refreshes = refreshes.clone();
        move || {
            let fresh = fresh.clone();
            refreshes.fetch_add(1, Ordering::Relaxed);
            async move {
                tokio::task::yield_now().await;
                Some(fresh)
            }
        }
    })
    .expect("attach expired grant");
    let (first, second) = tokio::join!(grant.resolve(), grant.resolve());
    let held = first.expect("first redemption");
    let header = second
        .expect("second redemption")
        .into_header_if_current()
        .expect("current grant");
    assert_eq!(header.to_str().expect("bearer"), format!("Bearer {fresh}"));
    assert!(header.is_sensitive());
    assert_eq!(refreshes.load(Ordering::Relaxed), 1);

    grant.invalidate_access_token();
    assert!(held.into_header_if_current().is_none());
    assert!(grant.resolve().await.is_some());
    assert_eq!(refreshes.load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn unlink_during_refresh_prevents_publication_and_future_refreshes() {
    let now = OffsetDateTime::now_utc().unix_timestamp();
    let entered = Arc::new(Notify::new());
    let resume = Arc::new(Notify::new());
    let grant = JwtBearerGrant::new(&token("first", now - 1), Vec::new(), {
        let entered = entered.clone();
        let resume = resume.clone();
        move || {
            let resume = resume.clone();
            entered.notify_one();
            async move {
                resume.notified().await;
                Some(token("first", now + 600))
            }
        }
    })
    .expect("attach expired grant");
    let (result, ()) = tokio::join!(grant.resolve(), async {
        entered.notified().await;
        grant.revoke();
    });
    assert!(result.is_none());
    grant.invalidate_access_token();
    assert!(grant.resolve().await.is_none());
    resume.notify_one();
}

#[tokio::test]
async fn disconnect_after_issuer_acceptance_does_not_spend_a_rotating_credential_twice() {
    let now = OffsetDateTime::now_utc().unix_timestamp();
    let entered = Arc::new(Notify::new());
    let saved = Arc::new(Notify::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let grant = Arc::new(
        JwtBearerGrant::new(&token("first", now - 1), Vec::new(), {
            let entered = entered.clone();
            let saved = saved.clone();
            let calls = calls.clone();
            move || {
                let saved = saved.clone();
                calls.fetch_add(1, Ordering::Relaxed);
                entered.notify_one();
                async move {
                    saved.notified().await;
                    Some(token("first", now + 600))
                }
            }
        })
        .expect("attach"),
    );
    let request = tokio::spawn({
        let grant = grant.clone();
        async move { grant.resolve().await.is_some() }
    });
    entered.notified().await;
    request.abort();
    assert!(request.await.unwrap_err().is_cancelled());
    saved.notify_one();
    assert!(grant.resolve().await.is_some());
    assert_eq!(calls.load(Ordering::Relaxed), 1);
}

#[tokio::test(start_paused = true)]
async fn ambiguous_refresh_timeout_requires_a_new_attachment() {
    let now = OffsetDateTime::now_utc().unix_timestamp();
    let grant = JwtBearerGrant::new(&token("first", now - 1), Vec::new(), std::future::pending)
        .expect("attach expired grant");
    assert!(grant.resolve().await.is_none());
    assert!(!grant.is_active());
    assert!(grant.resolve().await.is_none());
}

#[tokio::test]
async fn missing_issuer_response_does_not_retry_a_potentially_consumed_grant() {
    let expires_at = OffsetDateTime::now_utc().unix_timestamp() - 1;
    let calls = Arc::new(AtomicUsize::new(0));
    let grant = JwtBearerGrant::new(&token("first", expires_at), Vec::new(), {
        let calls = calls.clone();
        move || {
            calls.fetch_add(1, Ordering::Relaxed);
            async { None }
        }
    })
    .expect("attach expired grant");
    assert!(grant.resolve().await.is_none());
    assert!(grant.resolve().await.is_none());
    assert_eq!(calls.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn a_queued_refresh_respects_unlink_and_cannot_spend_the_credential_twice() {
    for revoke_before_start in [false, true] {
        let expired = OffsetDateTime::now_utc().unix_timestamp() - 1;
        let calls = Arc::new(AtomicUsize::new(0));
        let grant = JwtBearerGrant::new(&token("first", expired), Vec::new(), {
            let calls = Arc::clone(&calls);
            move || -> std::future::Ready<Option<String>> {
                calls.fetch_add(1, Ordering::Relaxed);
                panic!("issuer exchange already queued");
            }
        })
        .expect("attach expired grant");

        // Drop the waiter before the spawned exchange runs. The task must revoke on
        // its own, even if nobody observes the JoinError through resolve().
        tokio::select! {
            biased;
            _ = grant.resolve() => panic!("the refresh should still be queued"),
            () = std::future::ready(()) => {}
        }
        let pending = grant
            .cache
            .lock()
            .await
            .pending
            .take()
            .expect("queued refresh");
        if revoke_before_start {
            grant.revoke();
            assert!(pending.await.unwrap().is_none());
        } else {
            assert!(matches!(pending.await, Err(err) if err.is_panic()));
        }
        assert!(!grant.is_active());
        assert!(grant.resolve().await.is_none());
        assert_eq!(
            calls.load(Ordering::Relaxed),
            usize::from(!revoke_before_start)
        );
    }
}

#[tokio::test]
async fn a_held_bearer_checks_only_its_issuing_grant() {
    let expires = OffsetDateTime::now_utc().unix_timestamp() + 600;
    let first = JwtBearerGrant::new(&token("first", expires), Vec::new(), std::future::pending)
        .expect("attach first grant");
    let second = JwtBearerGrant::new(&token("second", expires), Vec::new(), std::future::pending)
        .expect("attach second grant");
    let held_first = first.resolve().await.expect("first bearer");
    let held_second = second.resolve().await.expect("second bearer");

    first.revoke();
    assert!(held_first.into_header_if_current().is_none());
    assert!(held_second.into_header_if_current().is_some());
}

#[tokio::test]
async fn invalidation_during_an_invalid_issuer_response_cannot_retry_it() {
    let now = OffsetDateTime::now_utc().unix_timestamp();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let grant = JwtBearerGrant::new(&token("first", now - 1), Vec::new(), {
        let entered = entered.clone();
        let release = release.clone();
        let calls = calls.clone();
        move || {
            let release = release.clone();
            calls.fetch_add(1, Ordering::Relaxed);
            entered.notify_one();
            async move {
                release.notified().await;
                Some(token("different-grant", now + 600))
            }
        }
    })
    .expect("attach expired grant");
    let (result, ()) = tokio::join!(grant.resolve(), async {
        entered.notified().await;
        grant.invalidate_access_token();
    });
    assert!(result.is_none());
    let mut lifecycle = grant.generation.subscribe();
    release.notify_one();
    lifecycle
        .wait_for(|generation| *generation == 0)
        .await
        .expect("withdraw without a waiter");
    assert!(grant.resolve().await.is_none());
    assert_eq!(calls.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn refresh_accepts_reordered_nested_claims_and_keeps_the_guest_alias() {
    let now = OffsetDateTime::now_utc().unix_timestamp();
    // Raw JSON preserves the issuer's key order even when serde_json sorts object keys.
    let issue = |identity: &str, exp: i64| {
        let payload = format!(r#"{{"exp":{exp},"role":"reader","identity":{identity}}}"#);
        let raw = serde_json::value::RawValue::from_string(payload).unwrap();
        jsonwebtoken::encode(
            &Header::new(Algorithm::HS256),
            &raw,
            &EncodingKey::from_secret(&[0x27; 32]),
        )
        .unwrap()
    };
    let original = issue(r#"{"team":"eng","scope":"read"}"#, now - 1);
    let renewed = issue(r#"{"scope":"read","team":"eng"}"#, now + 600);
    let grant = JwtBearerGrant::new(&original, vec!["role".into()], {
        let renewed = renewed.clone();
        move || std::future::ready(Some(renewed.clone()))
    })
    .expect("attach expired grant");
    let alias = grant.alias().to_owned();
    let bearer = grant
        .resolve()
        .await
        .expect("refresh reordered claims")
        .into_header_if_current()
        .expect("active grant");
    assert_eq!(bearer.to_str().unwrap(), format!("Bearer {renewed}"));
    assert_eq!(grant.alias(), alias);
}

#[tokio::test]
async fn rotation_cannot_change_hidden_authority_or_fall_back_to_an_old_bearer() {
    let now = OffsetDateTime::now_utc().unix_timestamp();
    let grant = JwtBearerGrant::new(&token("first", now + 600), Vec::new(), move || async move {
        Some(token("second", now + 600))
    })
    .expect("attach grant");
    let previous = grant.resolve().await.expect("initial access token");
    grant.invalidate_access_token();
    assert!(grant.resolve().await.is_none());
    assert!(previous.into_header_if_current().is_none());
}
