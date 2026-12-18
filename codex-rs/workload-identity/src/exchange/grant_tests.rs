use std::collections::BTreeMap;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use codex_http_client::DestinationPolicy;
use codex_http_client::HttpClientFactory;
use codex_http_client::NetworkPolicyController;
use codex_http_client::OutboundProxyPolicy;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;
use url::form_urlencoded;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::ResponseTemplate;
use wiremock::matchers::header;
use wiremock::matchers::method;
use wiremock::matchers::path;

use super::WorkloadGrantRoute;
use crate::WorkloadIdentityError::ExchangeRejected;
use crate::WorkloadIdentityError::InvalidExchangeResponse;
use crate::WorkloadIdentityExchange;
use crate::exchange::tests::assertion_file;
use crate::exchange::tests::make_exchange as unmanaged_exchange;

const EXCHANGE: &str = "urn:ietf:params:oauth:grant-type:token-exchange";
const WAG: &str = "urn:ietf:params:oauth:token-type:wag";
const JWT_BEARER_GRANT_TYPE: &str = "urn:ietf:params:oauth:grant-type:jwt-bearer";
const PARTNER: &str = "https://partner.example/oauth";
const PLATFORM: &str = "https://platform.example";
const BROKER_ISSUER: &str = "https://broker.example/tenant/";
const MATCHED_TTLS: (u64, u64) = (30, 30);
const RUNTIME: &str = "runtime.assertion+secret";

fn factory() -> HttpClientFactory {
    let controller = NetworkPolicyController::default();
    let policy = controller.policy();
    assert!(controller.publish(policy.revision(), DestinationPolicy::Unrestricted));
    HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault).with_network_policy(policy)
}

fn make_exchange(file: std::path::PathBuf, auth: &MockServer) -> WorkloadIdentityExchange {
    let mut exchange = unmanaged_exchange(file, auth);
    exchange.network_policy = factory().network_policy().clone();
    exchange
}

fn route(auth: &MockServer, broker: &MockServer) -> WorkloadGrantRoute {
    WorkloadGrantRoute {
        federation_rule_id: "idpm_rule_one".into(),
        workspace_id: "ws".into(),
        wif_token_endpoint: format!("{}/oauth/token", auth.uri()),
        platform_issuer: PLATFORM.into(),
        broker_issuer: BROKER_ISSUER.into(),
        broker_token_endpoint: format!("{}/oauth/token", broker.uri()),
        partner_issuer: PARTNER.into(),
    }
}

// Only the envelope and claims are inspected locally. No real keys or credentials.
fn token(claims: Value) -> String {
    let header = URL_SAFE_NO_PAD.encode(br#"{"typ":"application/oauth-wag+jwt","alg":"ES256"}"#);
    let body = URL_SAFE_NO_PAD.encode(claims.to_string());
    format!("{header}.{body}.c2ln")
}

fn responses((platform_ttl, broker_ttl): (u64, u64)) -> (Value, Value) {
    let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_secs();
    let platform = token(json!({
        "iss": PLATFORM, "sub": "job", "aud": BROKER_ISSUER,
        "jti": "one", "iat": now, "exp": now + platform_ttl,
    }));
    let enterprise = token(json!({
        "iss": BROKER_ISSUER, "sub": "spiffe://enterprise.example/job", "aud": PARTNER,
        "jti": "two", "iat": now, "exp": now + broker_ttl, "platform_iss": PLATFORM,
    }));
    let first = json!({
        "access_token": platform, "token_type": "n_a", "issued_token_type": WAG,
        "expires_in": platform_ttl, "expires_at": now + platform_ttl,
        "wif_product": "chatgpt", "chatgpt_account_id": "ws",
    });
    let second = json!({
        "access_token": enterprise, "token_type": "N_A", "issued_token_type": WAG,
        "expires_in": broker_ttl,
    });
    (first, second)
}

fn set_claim(response: &mut Value, key: &str, value: Value) {
    let jwt = response["access_token"].as_str().unwrap();
    let mut claims: Value = super::decode(jwt.split('.').nth(1).unwrap()).unwrap();
    claims[key] = value;
    response["access_token"] = json!(token(claims));
}

async fn serve(server: &MockServer, response: ResponseTemplate) {
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .and(header("content-type", "application/x-www-form-urlencoded"))
        .respond_with(response)
        .expect(1)
        .mount(server)
        .await;
}

async fn form(server: &MockServer) -> BTreeMap<String, String> {
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].url.query().is_none());
    assert!(!requests[0].headers.contains_key("authorization"));
    let mut result = BTreeMap::new();
    for (key, value) in form_urlencoded::parse(&requests[0].body).into_owned() {
        assert!(result.insert(key, value).is_none());
    }
    result
}

#[tokio::test]
async fn workload_grant_uses_two_distinct_exchanges_and_only_returns_second() {
    let (_dir, file) = assertion_file(RUNTIME);
    let auth = MockServer::start().await;
    let broker = MockServer::start().await;
    let (first, second) = responses(MATCHED_TTLS);
    serve(&auth, ResponseTemplate::new(200).set_body_json(&first)).await;
    serve(&broker, ResponseTemplate::new(200).set_body_json(&second)).await;
    let context = r#"{"instance_id":"build-one"}"#;
    let mut exchange = make_exchange(file, &auth);
    exchange.config.workload_identity_context = Some(context.into());
    let output = exchange
        .workload_grant(&route(&auth, &broker), &factory())
        .await
        .unwrap();
    assert_eq!(
        form(&auth).await,
        BTreeMap::from([
            ("grant_type".into(), JWT_BEARER_GRANT_TYPE.into()),
            ("assertion".into(), RUNTIME.into()),
            ("federation_rule_id".into(), "idpm_rule_one".into()),
            ("requested_token_type".into(), WAG.into()),
            ("broker_issuer".into(), BROKER_ISSUER.into()),
            ("workload_identity_context".into(), context.into()),
        ])
    );
    let subject = first["access_token"].as_str().unwrap();
    assert_eq!(
        form(&broker).await,
        BTreeMap::from([
            ("grant_type".into(), EXCHANGE.into()),
            ("subject_token".into(), subject.into()),
            ("subject_token_type".into(), WAG.into()),
            ("requested_token_type".into(), WAG.into()),
            ("audience".into(), PARTNER.into()),
        ])
    );
    assert_eq!(format!("{output:?}"), "WorkloadGrant([redacted])");
    let expected = json!({"assertion": second["access_token"]});
    assert_eq!(serde_json::to_value(output).unwrap(), expected);
}

#[tokio::test]
async fn workload_grant_rejects_invalid_first_response_before_contacting_broker() {
    let (_dir, file) = assertion_file(RUNTIME);
    let broker = MockServer::start().await;
    let other = MockServer::start().await;
    let untrusted = format!("{}/oauth/token", other.uri());
    let wrong_path = format!("{}/other", broker.uri());
    for (key, value) in [
        ("issued_token_type", json!("access_token")),
        ("token_type", json!("Bearer")),
        ("expires_in", json!(0)),
        ("expires_at", json!(1)),
        ("expires_at", Value::Null),
        ("access_token", json!("not-a-jwt")),
        ("partner_issuer", json!("https://other.example")),
        ("chatgpt_account_id", Value::Null),
        ("chatgpt_account_id", json!("other-workspace")),
        ("broker_token_endpoint", json!(wrong_path)),
        ("broker_token_endpoint", json!("https://u@x.test")),
        ("broker_issuer", json!("https://other.example")),
        ("response_scope", json!("builds.read")),
        ("response_resource", json!("https://builds.example")),
        ("iss", json!("https://wrong.example")),
        ("aud", json!("https://wrong.example")),
        ("nbf", json!(u64::MAX)),
        ("scope", json!("builds.read")),
        ("resource", json!("https://builds.example")),
        ("broker_token_endpoint", json!(untrusted)),
        ("refresh_token", json!("secret")),
        ("wif_product", Value::Null),
        ("wif_product", json!("api")),
    ] {
        let auth = MockServer::start().await;
        let (mut first, _) = responses(MATCHED_TTLS);
        match key {
            "response_scope" => first["scope"] = value,
            "response_resource" => first["resource"] = value,
            "iss" | "aud" | "scope" | "resource" | "nbf" => set_claim(&mut first, key, value),
            _ if value.is_null() => {
                first.as_object_mut().unwrap().remove(key);
            }
            _ => first[key] = value,
        }
        serve(&auth, ResponseTemplate::new(200).set_body_json(first)).await;
        let error = make_exchange(file.clone(), &auth)
            .workload_grant(&route(&auth, &broker), &factory())
            .await
            .unwrap_err();
        assert!(matches!(error, InvalidExchangeResponse), "{key}");
    }
    assert!(other.received_requests().await.unwrap().is_empty());
    assert!(broker.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn workload_grant_never_retries_redirects_or_falls_back() {
    let (_dir, file) = assertion_file(RUNTIME);
    let other = MockServer::start().await;
    let wif = [307, 503].map(|s| (s, true));
    let broker_failures = [307, 400, 503, 200].map(|s| (s, false));
    for (status, first_hop) in wif.into_iter().chain(broker_failures) {
        let auth = MockServer::start().await;
        let broker = MockServer::start().await;
        let (first, mut second) = responses(MATCHED_TTLS);
        if status == 200 {
            second["token_type"] = json!("Bearer");
        }
        let failure = ResponseTemplate::new(status)
            .insert_header("location", other.uri())
            .set_body_json(&second);
        if first_hop {
            serve(&auth, failure).await;
        } else {
            serve(&auth, ResponseTemplate::new(200).set_body_json(&first)).await;
            serve(&broker, failure).await;
        }
        let failure = make_exchange(file.clone(), &auth)
            .workload_grant(&route(&auth, &broker), &factory())
            .await
            .unwrap_err();
        if status == 200 {
            assert!(matches!(failure, InvalidExchangeResponse));
        } else {
            assert!(matches!(failure, ExchangeRejected(code) if code == status));
        }
        assert_eq!(auth.received_requests().await.unwrap().len(), 1);
        let calls = broker.received_requests().await.unwrap();
        assert_eq!(calls.len(), usize::from(!first_hop));
        let message = format!("{failure:?} {failure}");
        for value in [
            RUNTIME,
            &RUNTIME.replace('+', "%2B"),
            first["access_token"].as_str().unwrap(),
            second["access_token"].as_str().unwrap(),
        ] {
            assert!(!message.contains(value));
        }
    }
    assert!(other.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn workload_grant_rejects_wrong_or_overlong_broker_claims() {
    let (_dir, file) = assertion_file(RUNTIME);
    for (lifetimes, change) in [
        (MATCHED_TTLS, Some(("aud", json!("https://wrong.example")))),
        (MATCHED_TTLS, Some(("iss", json!("https://other.example")))),
        (
            MATCHED_TTLS,
            Some(("platform_iss", json!("https://other.example"))),
        ),
        (MATCHED_TTLS, Some(("jti", json!("one")))),
        (MATCHED_TTLS, Some(("exp", json!(1)))),
        (MATCHED_TTLS, Some(("exp", json!(u64::MAX)))),
        (MATCHED_TTLS, Some(("nbf", json!(u64::MAX)))),
        // Both grants are valid individually, but the second outlives the first.
        ((30, 31), None),
    ] {
        let auth = MockServer::start().await;
        let broker = MockServer::start().await;
        let (first, mut second) = responses(lifetimes);
        if let Some((key, value)) = change {
            set_claim(&mut second, key, value);
        }
        serve(&auth, ResponseTemplate::new(200).set_body_json(first)).await;
        serve(&broker, ResponseTemplate::new(200).set_body_json(second)).await;
        let error = make_exchange(file.clone(), &auth)
            .workload_grant(&route(&auth, &broker), &factory())
            .await
            .unwrap_err();
        assert!(matches!(error, InvalidExchangeResponse));
    }
}
