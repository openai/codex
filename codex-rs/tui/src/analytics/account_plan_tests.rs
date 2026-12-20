//! Server plan discovery survives stale token claims and remains bound to the connected identity.

use super::tests::live;
use super::*;
use pretty_assertions::assert_eq;
use serde_json::json;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::ResponseTemplate;
use wiremock::matchers::header;
use wiremock::matchers::method;
use wiremock::matchers::path;

#[tokio::test]
async fn refresh_uses_server_plan_and_routes_with_unchanged_credentials() {
    let server = MockServer::start().await;
    let (server_login, client) = live(&server, "team").await;
    for endpoint in [
        "/backend-api/wham/usage/daily-workspace-user-token-usage-breakdown",
        "/backend-api/wham/usage/daily-workspace-user-credit-usage",
    ] {
        Mock::given(method("GET"))
            .and(path(endpoint))
            .and(header("chatgpt-account-id", "account-a"))
            .respond_with(
                ResponseTemplate::new(/*s*/ 200)
                    .set_body_json(json!({"breakdown": "product", "series": [], "data": []})),
            )
            .expect(/*r*/ 1)
            .mount(&server)
            .await;
    }
    let first = client
        .history(Report::Credits, /*days*/ 7, Grouping::Surface)
        .await
        .unwrap();
    assert_eq!(client.session().await.unwrap().kind, AccountKind::Business);
    assert_eq!(
        client
            .history(Report::Credits, /*days*/ 7, Grouping::Surface)
            .await
            .unwrap(),
        first
    );
    server_login
        .status
        .send_modify(|auth| auth["plan"] = json!("enterprise"));
    let refreshed = Live::new(client.server.clone(), client.http.clone(), client.end_date);
    refreshed
        .history(Report::Credits, /*days*/ 7, Grouping::Surface)
        .await
        .unwrap();
    assert_eq!(
        refreshed.session().await.unwrap().kind,
        AccountKind::Enterprise
    );
    server.verify().await;
}

#[tokio::test]
async fn failed_plan_discovery_can_retry_without_using_token_plan() {
    for plan in [json!(null), json!(42)] {
        let server = MockServer::start().await;
        let (login, client) = live(&server, "plus").await;
        login.status.send_modify(|auth| auth["plan"] = plan);
        assert_eq!(
            client.session().await.err().unwrap(),
            "Couldn't load account plan. Press R to retry Analytics."
        );
        super::tests::sign_in(&login.status, "account-a", "user-a", "plus");
        assert_eq!(client.session().await.unwrap().kind, AccountKind::Consumer);
        server.verify().await;
    }
}
