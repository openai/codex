use crate::outgoing_message::OutgoingEnvelope;
use codex_app_server_protocol::ExperimentalApi;
use codex_app_server_protocol::ServerNotification;
use codex_app_server_protocol::ServerRequest;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::warn;

pub use codex_app_server_transport::AppServerTransport;
pub(crate) use codex_app_server_transport::CHANNEL_CAPACITY;
pub(crate) use codex_app_server_transport::ConnectionId;
pub(crate) use codex_app_server_transport::ConnectionOrigin;
pub(crate) use codex_app_server_transport::DaemonShutdownAccess;
pub(crate) use codex_app_server_transport::OutgoingMessage;
pub(crate) use codex_app_server_transport::QueuedOutgoingMessage;
pub(crate) use codex_app_server_transport::RemoteControlEnableError;
pub(crate) use codex_app_server_transport::RemoteControlHandle;
pub(crate) use codex_app_server_transport::RemoteControlPolicy;
pub(crate) use codex_app_server_transport::RemoteControlStartConfig;
pub use codex_app_server_transport::RemoteControlStartupMode;
pub(crate) use codex_app_server_transport::RemoteControlUnavailable;
pub(crate) use codex_app_server_transport::TransportEvent;
pub(crate) use codex_app_server_transport::acquire_app_server_startup_lock;
pub use codex_app_server_transport::app_server_control_socket_path;
pub(crate) use codex_app_server_transport::app_server_startup_lock_path;
pub(crate) use codex_app_server_transport::start_control_socket_acceptor;
pub(crate) use codex_app_server_transport::start_remote_control;
pub(crate) use codex_app_server_transport::start_stdio_connection;
pub(crate) use codex_app_server_transport::start_websocket_acceptor;
pub use codex_app_server_transport::take_remote_control_disabled_env;
pub use codex_app_server_transport::verified_local_daemon_socket;

/// The writer can outlive the session. Retain only its delivery policy, published
/// after the initialize reply send returns and before registration starts.
#[derive(Debug, Default)]
pub(crate) struct ConnectionRouting(OnceLock<Arc<DeliveryPolicy>>);

impl ConnectionRouting {
    pub(crate) fn publish(&self, policy: Arc<DeliveryPolicy>) -> Option<OpenBroadcasts> {
        self.0.set(Arc::clone(&policy)).ok()?;
        Some(OpenBroadcasts(policy))
    }

    fn policy(&self) -> Option<&DeliveryPolicy> {
        self.0.get().map(Arc::as_ref)
    }
}

#[derive(Debug)]
pub(crate) struct DeliveryPolicy {
    pub(crate) experimental_api: bool,
    opted_out: HashSet<String>,
    broadcasts_open: AtomicBool,
}

impl DeliveryPolicy {
    pub(crate) fn new(experimental_api: bool, opted_out: HashSet<String>) -> Self {
        Self {
            experimental_api,
            opted_out,
            broadcasts_open: AtomicBool::new(/*v*/ false),
        }
    }

    pub(crate) fn opts_out(&self, method: &str) -> bool {
        self.opted_out.contains(method)
    }
}

/// Only the host that published the filters can open broadcasts.
#[must_use]
pub(crate) struct OpenBroadcasts(Arc<DeliveryPolicy>);

impl OpenBroadcasts {
    pub(crate) fn open(self) {
        self.0.broadcasts_open.store(true, Ordering::Release);
    }
}

pub(crate) struct OutboundConnectionState {
    routing: Arc<ConnectionRouting>,
    writer: mpsc::Sender<QueuedOutgoingMessage>,
    disconnect_sender: Option<CancellationToken>,
}

impl OutboundConnectionState {
    pub(crate) fn new(
        writer: mpsc::Sender<QueuedOutgoingMessage>,
        routing: Arc<ConnectionRouting>,
        disconnect_sender: Option<CancellationToken>,
    ) -> Self {
        Self {
            routing,
            writer,
            disconnect_sender,
        }
    }

    fn can_disconnect(&self) -> bool {
        self.disconnect_sender.is_some()
    }

    pub(crate) fn request_disconnect(&self) {
        if let Some(disconnect_sender) = &self.disconnect_sender {
            disconnect_sender.cancel();
        }
    }
}

fn should_skip_notification_for_connection(
    policy: Option<&DeliveryPolicy>,
    message: &OutgoingMessage,
) -> bool {
    let OutgoingMessage::AppServerNotification(envelope) = message else {
        return false;
    };
    let notification = &envelope.notification;
    (!policy.is_some_and(|policy| policy.experimental_api)
        && notification.experimental_reason().is_some())
        || policy.is_some_and(|policy| policy.opts_out(&notification.to_string()))
}

fn disconnect_connection(
    connections: &mut HashMap<ConnectionId, OutboundConnectionState>,
    connection_id: ConnectionId,
) -> bool {
    if let Some(connection_state) = connections.remove(&connection_id) {
        connection_state.request_disconnect();
        return true;
    }
    false
}

async fn send_message_to_connection(
    connections: &mut HashMap<ConnectionId, OutboundConnectionState>,
    connection_id: ConnectionId,
    message: OutgoingMessage,
    write_complete_tx: Option<tokio::sync::oneshot::Sender<()>>,
) -> bool {
    let Some(connection_state) = connections.get(&connection_id) else {
        warn!("dropping message for disconnected connection: {connection_id:?}");
        return false;
    };
    let policy = connection_state.routing.policy();
    let message = filter_outgoing_message_for_connection(policy, message);
    if should_skip_notification_for_connection(policy, &message) {
        return false;
    }

    let writer = connection_state.writer.clone();
    let optional_progress = matches!(
        &message,
        OutgoingMessage::AppServerNotification(envelope)
            if matches!(&envelope.notification, ServerNotification::ThreadSearchPartial(_))
    );
    let queued_message = QueuedOutgoingMessage {
        message,
        write_complete_tx,
    };
    if optional_progress {
        // Keep room for the required response that follows optional progress.
        if writer.capacity() <= 1 {
            return false;
        }
        if let Err(mpsc::error::TrySendError::Closed(_)) = writer.try_send(queued_message) {
            return disconnect_connection(connections, connection_id);
        }
        false
    } else if connection_state.can_disconnect() {
        match writer.try_send(queued_message) {
            Ok(()) => false,
            Err(mpsc::error::TrySendError::Full(_)) => {
                warn!(
                    "disconnecting slow connection after outbound queue filled: {connection_id:?}"
                );
                disconnect_connection(connections, connection_id)
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                disconnect_connection(connections, connection_id)
            }
        }
    } else if writer.send(queued_message).await.is_err() {
        disconnect_connection(connections, connection_id)
    } else {
        false
    }
}

fn filter_outgoing_message_for_connection(
    policy: Option<&DeliveryPolicy>,
    message: OutgoingMessage,
) -> OutgoingMessage {
    let experimental_api_enabled = policy.is_some_and(|policy| policy.experimental_api);
    match message {
        OutgoingMessage::Request(ServerRequest::CommandExecutionRequestApproval {
            request_id,
            mut params,
        }) => {
            if !experimental_api_enabled {
                params.strip_experimental_fields();
            }
            OutgoingMessage::Request(ServerRequest::CommandExecutionRequestApproval {
                request_id,
                params,
            })
        }
        _ => message,
    }
}

pub(crate) async fn route_outgoing_envelope(
    connections: &mut HashMap<ConnectionId, OutboundConnectionState>,
    envelope: OutgoingEnvelope,
) {
    match envelope {
        OutgoingEnvelope::ToConnection {
            connection_id,
            message,
            write_complete_tx,
        } => {
            let _ =
                send_message_to_connection(connections, connection_id, message, write_complete_tx)
                    .await;
        }
        OutgoingEnvelope::Broadcast { message } => {
            let target_connections: Vec<ConnectionId> = connections
                .iter()
                .filter_map(|(connection_id, connection_state)| {
                    let policy = connection_state.routing.policy()?;
                    if policy.broadcasts_open.load(Ordering::Acquire)
                        && !should_skip_notification_for_connection(Some(policy), &message)
                    {
                        Some(*connection_id)
                    } else {
                        None
                    }
                })
                .collect();

            let messages = std::iter::repeat_n(message, target_connections.len());
            for (connection_id, message) in target_connections.into_iter().zip(messages) {
                let _ = send_message_to_connection(
                    connections,
                    connection_id,
                    message,
                    /*write_complete_tx*/ None,
                )
                .await;
            }
        }
    }
}

#[cfg(test)]
#[path = "transport_tests.rs"]
mod tests;
