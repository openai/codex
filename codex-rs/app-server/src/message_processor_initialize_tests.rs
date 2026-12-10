#![cfg(test)]
//! Checks what the router delivers while a new connection is registering.

use super::ConnectionSessionState;
use super::message_processor_tracing_tests::TEST_CONNECTION_ID;
use super::message_processor_tracing_tests::build_test_processor;
use super::message_processor_tracing_tests::read_response;
use crate::outgoing_message::OutgoingEnvelope;
use crate::outgoing_message::OutgoingMessage;
use crate::transport::AppServerTransport;
use crate::transport::ConnectionId;
use crate::transport::ConnectionOrigin;
use crate::transport::ConnectionRouting;
use crate::transport::OutboundConnectionState;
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
use codex_app_server_protocol::ProjectChangeType;
use codex_app_server_protocol::ProjectChangedNotification;
use codex_app_server_protocol::RemoteControlConnectionStatus;
use codex_app_server_protocol::RemoteControlStatusChangedNotification;
use codex_app_server_protocol::RequestId;
use codex_app_server_protocol::ServerNotification;
use codex_app_server_protocol::ServerNotificationEnvelope;
use codex_config::types::AuthCredentialsStoreMode;
use codex_features::Feature;
use codex_login::AuthManager;
use core_test_support::load_default_config_for_test;
use pretty_assertions::assert_eq;
use serde_json::json;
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
    let session = Arc::new(ConnectionSessionState::new(ConnectionOrigin::InProcess));
    let (writer, mut received) = mpsc::channel(/*buffer*/ 1);
    let mut connections = HashMap::from([(
        TEST_CONNECTION_ID,
        OutboundConnectionState::new(
            writer,
            Arc::clone(&session.routing),
            /*disconnect_sender*/ None,
        ),
    )]);
    let request = ClientRequest::Initialize {
        request_id: RequestId::Integer(1),
        params: InitializeParams {
            client_info: ClientInfo {
                name: "embedded-test".into(),
                ..Default::default()
            },
            capabilities: Some(InitializeCapabilities {
                experimental_api: true,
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
        session,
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
    assert_eq!(
        received.try_recv().is_ok(),
        !opt_out,
        "delivery of account/updated"
    );

    // Embedded clients can already receive experimental broadcasts during registration.
    let message = OutgoingMessage::AppServerNotification(ServerNotificationEnvelope {
        notification: ServerNotification::ProjectChanged(ProjectChangedNotification {
            project_id: "project".into(),
            change_type: ProjectChangeType::Updated,
        }),
        emitted_at_ms: None,
    });
    route_outgoing_envelope(&mut connections, OutgoingEnvelope::Broadcast { message }).await;
    received.try_recv().expect("experimental broadcast");

    drop(registration);
    initialize.await;
    processor.shutdown_threads().await;
    processor.drain_background_tasks().await;
    Ok(())
}

async fn signed_out_processor(
    home: &tempfile::TempDir,
) -> anyhow::Result<(
    Arc<super::MessageProcessor>,
    mpsc::Receiver<OutgoingEnvelope>,
)> {
    let mut config = load_default_config_for_test(home).await;
    // A signed-out processor would otherwise fetch the plugin marketplace on startup.
    config.features.disable(Feature::Plugins)?;
    let config = Arc::new(config);
    let auth =
        AuthManager::shared_from_config(config.as_ref(), /*enable_codex_api_key_env*/ false)
            .await?;
    Ok(build_test_processor(config, auth).await)
}

#[test_case(ConnectionOrigin::RemoteControl, "codex_chatgpt_ios_remote", true; "ios")]
#[test_case(ConnectionOrigin::RemoteControl, "codex_chatgpt_android_remote", true; "android")]
#[test_case(ConnectionOrigin::RemoteControl, "Codex Desktop", false; "desktop")]
#[test_case(ConnectionOrigin::Stdio, "codex_chatgpt_ios_remote", false; "local")]
#[tokio::test]
async fn mobile_remote_control_skips_mcp_startup_updates(
    origin: ConnectionOrigin,
    client_name: &str,
    muted: bool,
) -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let (processor, mut outgoing) = signed_out_processor(&home).await?;
    let session = Arc::new(ConnectionSessionState::new(origin));
    let request = serde_json::from_value(json!({
        "id": 1,
        "method": "initialize",
        "params": {
            "clientInfo": { "name": client_name, "version": "1" },
            "capabilities": { "optOutNotificationMethods": ["account/updated"] }
        }
    }))?;
    let _activation = processor
        .process_request(
            TEST_CONNECTION_ID,
            request,
            &AppServerTransport::Stdio,
            Arc::clone(&session),
        )
        .await
        .expect("initialize should activate the connection");
    let _: InitializeResponse = read_response(&mut outgoing, /*request_id*/ 1).await;
    assert!(session.opts_out("account/updated"));
    assert!(!session.opts_out("item/mcpToolCall/progress"));
    let (writer, received) = mpsc::channel(/*buffer*/ 1);
    let mut connections = HashMap::from([(
        TEST_CONNECTION_ID,
        OutboundConnectionState::new(
            writer,
            Arc::clone(&session.routing),
            /*disconnect_sender*/ None,
        ),
    )]);
    let notification = serde_json::from_value(json!({
        "method": "mcpServer/startupStatus/updated",
        "params": { "threadId": "thread", "name": "test", "status": "starting" }
    }))?;
    route_outgoing_envelope(
        &mut connections,
        OutgoingEnvelope::ToConnection {
            connection_id: TEST_CONNECTION_ID,
            message: OutgoingMessage::AppServerNotification(ServerNotificationEnvelope {
                notification,
                emitted_at_ms: None,
            }),
            write_complete_tx: None,
        },
    )
    .await;
    assert_eq!(received.is_empty(), muted);
    processor.shutdown_threads().await;
    processor.drain_background_tasks().await;
    Ok(())
}

#[test_case("remoteControl/status/changed", false; "muted")]
#[test_case("remoteControl/*", true; "only exact methods are muted")]
#[tokio::test]
async fn json_registration_filters_targets_before_joining_broadcasts(
    opt_out: &str,
    receives_status: bool,
) -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let (processor, mut outgoing) = signed_out_processor(&home).await?;
    let session = Arc::new(ConnectionSessionState::new(ConnectionOrigin::Stdio));
    let (writer, mut joining) = mpsc::channel(/*buffer*/ 2);
    let (other, existing) = mpsc::channel(/*buffer*/ 2);
    let mut connections = HashMap::from([
        (
            TEST_CONNECTION_ID,
            OutboundConnectionState::new(
                writer,
                Arc::clone(&session.routing),
                /*disconnect_sender*/ None,
            ),
        ),
        (
            ConnectionId(8),
            OutboundConnectionState::new(
                other,
                ConnectionRouting::ready(/*experimental_api*/ false, Default::default()),
                /*disconnect_sender*/ None,
            ),
        ),
    ]);
    let request = serde_json::from_value(json!({
        "id": 1,
        "method": "initialize",
        "params": {
            "clientInfo": { "name": "json-test", "version": "1" },
            "capabilities": { "optOutNotificationMethods": [opt_out] }
        }
    }))?;
    let activation = processor
        .process_request(
            TEST_CONNECTION_ID,
            request,
            &AppServerTransport::Stdio,
            session,
        )
        .await
        .expect("initialize should activate the connection");
    let _: InitializeResponse = read_response(&mut outgoing, /*request_id*/ 1).await;
    let status = RemoteControlStatusChangedNotification {
        status: RemoteControlConnectionStatus::Disabled,
        server_name: "test".into(),
        installation_id: "local".into(),
        environment_id: None,
    };
    let registration = processor
        .thread_processor
        .block_connection_registration()
        .await;
    let mut finish = std::pin::pin!(processor.finish_json_initialize(activation, status.clone()));
    let targeted = tokio::select! {
        _ = &mut finish => panic!("registration should still be blocked"),
        result = timeout(Duration::from_secs(/*secs*/ 30), outgoing.recv()) => result?.expect("startup status"),
    };
    let OutgoingEnvelope::ToConnection {
        connection_id: TEST_CONNECTION_ID,
        message: OutgoingMessage::AppServerNotification(event),
        ..
    } = &targeted
    else {
        panic!("expected a targeted status, got {targeted:?}");
    };
    let ServerNotification::RemoteControlStatusChanged(sent) = &event.notification else {
        panic!("expected remote control status");
    };
    assert_eq!(sent, &status);
    let message = OutgoingMessage::AppServerNotification(event.clone());

    route_outgoing_envelope(&mut connections, targeted).await;
    assert_eq!(joining.try_recv().is_ok(), receives_status);
    assert!(existing.is_empty());

    // The same status sent as a broadcast reaches only the existing connection.
    route_outgoing_envelope(
        &mut connections,
        OutgoingEnvelope::Broadcast {
            message: message.clone(),
        },
    )
    .await;
    assert!(joining.is_empty());
    assert_eq!(existing.len(), 1);

    drop(registration);
    finish.await;
    route_outgoing_envelope(&mut connections, OutgoingEnvelope::Broadcast { message }).await;
    assert_eq!(joining.try_recv().is_ok(), receives_status);
    assert_eq!(existing.len(), 2);
    processor.shutdown_threads().await;
    processor.drain_background_tasks().await;
    Ok(())
}
