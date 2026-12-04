#![cfg(test)]
//! Checks what the router delivers while a new connection is registering.

use super::message_processor_tracing_tests::TEST_CONNECTION_ID;
use super::message_processor_tracing_tests::build_test_processor;
use super::message_processor_tracing_tests::read_response;
use crate::outgoing_message::OutgoingEnvelope;
use crate::outgoing_message::OutgoingMessage;
use crate::transport::ConnectionState;
use crate::transport::route_outgoing_envelope;
use app_test_support::ChatGptAuthFixture;
use app_test_support::mount_workspace_routing;
use app_test_support::write_chatgpt_auth;
use codex_app_server_protocol::AccountUpdateReason;
use codex_app_server_protocol::ClientInfo;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::InitializeCapabilities;
use codex_app_server_protocol::InitializeParams;
use codex_app_server_protocol::InitializeResponse;
use codex_app_server_protocol::RequestId;
use codex_app_server_protocol::ServerNotification;
use codex_config::types::AuthCredentialsStoreMode;
use codex_login::AuthManager;
use core_test_support::load_default_config_for_test;
use pretty_assertions::assert_eq;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use test_case::test_case;
use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

#[test_case(true; "muted")]
#[test_case(false; "allowed")]
#[tokio::test]
async fn embedded_registration_respects_account_update_opt_out(
    opt_out: bool,
) -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let backend = wiremock::MockServer::start().await;
    mount_workspace_routing(&backend).await;
    std::fs::write(
        home.path().join("config.toml"),
        format!(
            "chatgpt_base_url = '{}/backend-api/'\ncli_auth_credentials_store = 'file'\n",
            backend.uri()
        ),
    )?;
    write_chatgpt_auth(
        home.path(),
        ChatGptAuthFixture::new("token").account_id("selected"),
        AuthCredentialsStoreMode::File,
    )?;
    let config = Arc::new(load_default_config_for_test(&home).await);
    let auth =
        AuthManager::shared_from_config(config.as_ref(), /*enable_codex_api_key_env*/ false)
            .await?;
    let (processor, mut outgoing) = build_test_processor(config, auth).await;
    let (writer, received) = mpsc::channel(/*buffer*/ 1);
    let (connection, outbound) = ConnectionState::in_process(writer);
    let mut connections = HashMap::from([(TEST_CONNECTION_ID, outbound)]);
    let request = ClientRequest::Initialize {
        request_id: RequestId::Integer(1),
        params: InitializeParams {
            client_info: ClientInfo {
                name: "embedded-test".into(),
                ..Default::default()
            },
            capabilities: Some(InitializeCapabilities {
                opt_out_notification_methods: opt_out.then(|| vec!["account/updated".into()]),
                ..Default::default()
            }),
        },
    };

    // Registration starts discovery before taking this lock. Route the real update
    // while initialize is still in progress, even when the writer should see nothing.
    let registration = processor
        .thread_processor
        .block_connection_registration()
        .await;
    let mut initialize = std::pin::pin!(processor.process_client_request(
        TEST_CONNECTION_ID,
        request,
        &connection,
        CancellationToken::new(),
    ));
    let workspace_update = async {
        let _: InitializeResponse = read_response(&mut outgoing, /*request_id*/ 1).await;
        loop {
            let envelope = outgoing.recv().await.expect("outgoing channel closed");
            if let OutgoingEnvelope::ToConnection {
                connection_id,
                message: OutgoingMessage::AppServerNotification(event),
                ..
            } = &envelope
                && *connection_id == TEST_CONNECTION_ID
                && let ServerNotification::AccountUpdated(account) = &event.notification
                && account.reason == Some(AccountUpdateReason::WorkspaceRoutingReady)
            {
                return envelope;
            }
        }
    };
    let envelope = tokio::select! {
        _ = &mut initialize => panic!("registration should still be blocked"),
        result = timeout(Duration::from_secs(/*secs*/ 30), workspace_update) => result?,
    };
    route_outgoing_envelope(&mut connections, envelope).await;
    assert!(!received.is_closed());
    assert_eq!(received.is_empty(), opt_out, "delivery of account/updated");

    drop(registration);
    initialize.await;
    processor.shutdown_threads().await;
    processor.drain_background_tasks().await;
    Ok(())
}
