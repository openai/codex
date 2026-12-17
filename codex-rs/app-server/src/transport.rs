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

/// The first elicitation can publish both a thread status change and the input request.
pub(crate) const MCP_INPUT_SLOTS: usize = 2;

/// The writer can outlive the session. Retain only its delivery policy, published
/// after the initialize reply send returns and before registration starts.
#[derive(Debug, Default)]
pub(crate) struct ConnectionRouting(OnceLock<Arc<DeliveryPolicy>>);

impl ConnectionRouting {
    pub(crate) fn publish(&self, policy: Arc<DeliveryPolicy>) -> Option<OpenBroadcasts> {
        self.0.set(Arc::clone(&policy)).ok()?;
        Some(OpenBroadcasts(policy))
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

enum Audience {
    Targeted,
    Broadcast,
}

struct Recipient {
    connection_id: ConnectionId,
    writer: mpsc::Sender<QueuedOutgoingMessage>,
    disconnect_on_full: bool,
    experimental_api: bool,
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

    fn select(
        &self,
        connection_id: ConnectionId,
        audience: Audience,
        message: &OutgoingMessage,
    ) -> Option<Recipient> {
        // Before publication only targeted messages can pass, with stable defaults.
        let policy = self.routing.0.get();
        if matches!(audience, Audience::Broadcast)
            && !policy.is_some_and(|policy| policy.broadcasts_open.load(Ordering::Acquire))
        {
            return None;
        }
        let experimental_api = policy.is_some_and(|policy| policy.experimental_api);
        if let OutgoingMessage::AppServerNotification(event) = message {
            let notification = &event.notification;
            if !experimental_api && notification.experimental_reason().is_some() {
                return None;
            }
            if let Some(policy) = policy
                && !policy.opted_out.is_empty()
                && policy.opts_out(&notification.to_string())
            {
                return None;
            }
        }
        Some(Recipient {
            connection_id,
            writer: self.writer.clone(),
            disconnect_on_full: self.disconnect_sender.is_some(),
            experimental_api,
        })
    }

    pub(crate) fn request_disconnect(&self) {
        if let Some(disconnect_sender) = &self.disconnect_sender {
            disconnect_sender.cancel();
        }
    }
}

fn disconnect_connection(
    connections: &mut HashMap<ConnectionId, OutboundConnectionState>,
    connection_id: ConnectionId,
) {
    if let Some(connection_state) = connections.remove(&connection_id) {
        connection_state.request_disconnect();
    }
}

async fn send_message_to_connection(
    connections: &mut HashMap<ConnectionId, OutboundConnectionState>,
    recipient: Recipient,
    mut message: OutgoingMessage,
    write_complete_tx: Option<tokio::sync::oneshot::Sender<()>>,
) {
    let Recipient {
        connection_id,
        writer,
        disconnect_on_full,
        experimental_api,
    } = recipient;
    if !experimental_api
        && let OutgoingMessage::Request(ServerRequest::CommandExecutionRequestApproval {
            params,
            ..
        }) = &mut message
    {
        params.strip_experimental_fields();
    }

    let reserved_slots = match &message {
        OutgoingMessage::AppServerNotification(envelope) => match &envelope.notification {
            ServerNotification::ThreadSearchPartial(_) => Some(1),
            ServerNotification::McpToolCallProgress(_) => Some(MCP_INPUT_SLOTS),
            _ => None,
        },
        _ => None,
    };
    let queued_message = QueuedOutgoingMessage {
        message,
        write_complete_tx,
    };
    if let Some(slots) = reserved_slots {
        if writer.capacity() <= slots {
            return;
        }
        if let Err(mpsc::error::TrySendError::Closed(_)) = writer.try_send(queued_message) {
            disconnect_connection(connections, connection_id);
        }
    } else if disconnect_on_full {
        match writer.try_send(queued_message) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                warn!(
                    "disconnecting slow connection after outbound queue filled: {connection_id:?}"
                );
                disconnect_connection(connections, connection_id);
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                disconnect_connection(connections, connection_id);
            }
        }
    } else if writer.send(queued_message).await.is_err() {
        disconnect_connection(connections, connection_id);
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
            let Some(connection) = connections.get(&connection_id) else {
                warn!("dropping message for disconnected connection: {connection_id:?}");
                return;
            };
            if let Some(recipient) = connection.select(connection_id, Audience::Targeted, &message)
            {
                send_message_to_connection(connections, recipient, message, write_complete_tx)
                    .await;
            }
        }
        OutgoingEnvelope::Broadcast { message } => {
            // A client that joins during a writer wait starts with the next broadcast.
            let recipients: Vec<_> = connections
                .iter()
                .filter_map(|(&id, connection)| {
                    connection.select(id, Audience::Broadcast, &message)
                })
                .collect();
            let messages = std::iter::repeat_n(message, recipients.len());
            for (recipient, message) in recipients.into_iter().zip(messages) {
                send_message_to_connection(
                    connections,
                    recipient,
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
