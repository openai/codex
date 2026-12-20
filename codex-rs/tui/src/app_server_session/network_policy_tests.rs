#![cfg(test)]

use super::*;
use codex_app_server_client::AppServerEvent;
use codex_app_server_client::CloudClient;
use codex_app_server_protocol::AccountUpdatedNotification;
use codex_app_server_protocol::ServerNotification;
use codex_http_client::NetworkPolicyDenied;
use pretty_assertions::assert_eq;
use serde_json::json;

#[tokio::test(start_paused = true)]
async fn shared_clients_observe_server_rules_and_revocation() {
    let (client, mut requests, events) = CloudClient::channel(/*capacity*/ 1);
    let mut session = AppServerSession::new(
        crate::backend_id::BackendId::new(),
        AppServerClient::Cloud(client),
        ThreadParamsMode::Remote,
    );
    let local = serde_json::from_value(json!({"network":{"domains": {
        "chatgpt.com": "allow", "us.chatgpt.com": "allow", "example.com": "deny"
    }}}))
    .unwrap();
    let network = NetworkPolicy::new(Some(&local));
    let policy = network.policy();
    let hosts = [
        "https://chatgpt.com",
        "https://us.chatgpt.com",
        "https://example.com",
    ];
    let access = || hosts.map(|host| policy.acquire(&host.parse().unwrap()).err());
    let denied = Some(NetworkPolicyDenied::Destination);
    let unavailable = Some(NetworkPolicyDenied::Unavailable);
    // Leave the first request unanswered. Only the retry can restore access.
    let refresh = tokio::spawn(network.refresh(session.request_handle()));
    let _unanswered = requests.recv().await.unwrap();
    let mut reply = async |requirements| {
        let command = requests.recv().await.unwrap();
        let response = json!({"requirements": requirements});
        command.response.send(Ok(Ok(response))).unwrap();
    };
    let rules = json!({"application": {"network": {
        "enabled": true, "domains": {"chatgpt.com": "allow", "us.chatgpt.com": "deny", "example.com": "allow"}
    }}});
    assert_eq!(access(), [unavailable; 3]);
    tokio::time::timeout(Duration::from_secs(10), reply(serde_json::Value::Null))
        .await
        .expect("retry after policy timeout");
    refresh.await.unwrap();
    assert_eq!(access(), [None, None, denied]);
    session.network_policy = Some(network);
    let update = |reason| {
        events
            .send(AppServerEvent::ServerNotification(Box::new(
                ServerNotification::AccountUpdated(AccountUpdatedNotification {
                    reason,
                    auth_mode: None,
                    plan_type: None,
                }),
            )))
            .unwrap()
    };
    let permit = policy.acquire(&hosts[0].parse().unwrap()).unwrap();
    let mut changes = policy.changes().unwrap();
    update(Some(
        codex_app_server_protocol::AccountUpdateReason::WorkspaceRoutingReady,
    ));
    session.next_event().await.unwrap();
    reply(rules).await;
    changes.changed().await.unwrap();
    assert_eq!(access(), [None, denied, denied]);
    assert_eq!(permit.check(), Ok(()));
    update(None);
    session.next_event().await.unwrap();
    assert_eq!(access(), [unavailable; 3]);
    changes.borrow_and_update();
    reply(serde_json::Value::Null).await;
    changes.changed().await.unwrap();
    assert_eq!(access(), [None, None, denied]);
    drop(events);
    assert!(session.next_event().await.is_none());
    assert_eq!(access(), [unavailable; 3]);
}

#[test]
fn missing_application_rules_do_not_grant_access() {
    let network = NetworkPolicy::new(/*rules*/ None);
    assert_eq!(network.destinations(json!({"requirements": {}})), None);
    assert_eq!(
        network.destinations(json!({"requirements": {"application": null}})),
        Some(DestinationPolicy::Unrestricted)
    );
}
