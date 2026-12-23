use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::Arc;
use std::time::Duration;

use codex_exec_server_protocol::JSONRPCMessage;
use codex_protocol::protocol::W3cTraceContext;
use futures::Sink;
use futures::SinkExt;
use futures::Stream;
use futures::StreamExt;
use prost::Message as ProstMessage;
use tokio::sync::mpsc;
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::Instant;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tokio_util::task::AbortOnDropHandle;
use tracing::debug;
use tracing::info;
use tracing::warn;
use uuid::Uuid;

use crate::ExecServerError;
use crate::client_inbound_request_limit::MAX_CLIENT_INBOUND_REQUEST_LEN;
use crate::client_inbound_request_limit::client_inbound_message_exceeded_limit;
use crate::connection::CHANNEL_CAPACITY;
use crate::connection::JsonRpcConnection;
use crate::connection::JsonRpcConnectionEvent;
use crate::connection::JsonRpcTransport;
use crate::connection::WEBSOCKET_KEEPALIVE_INTERVAL;
use crate::noise_channel::NoiseChannelIdentity;
use crate::noise_channel::NoiseChannelPublicKey;
use crate::noise_channel::PendingResponderHandshake;
use crate::noise_channel::noise_channel_prologue;
use crate::noise_relay::NOISE_RELAY_RESET_REASON;
use crate::noise_relay::admission::InboundAdmission;
use crate::noise_relay::executor_stream::ClosedNoiseVirtualStream;
use crate::noise_relay::executor_stream::NoiseStreamPeer;
use crate::noise_relay::executor_stream::NoiseVirtualStream;
use crate::noise_relay::executor_stream::spawn_noise_virtual_stream;
use crate::noise_relay::stream_handler::NoiseStreamHandler;
use crate::relay_proto::RelayData;
use crate::relay_proto::RelayHandshake;
use crate::relay_proto::RelayMessageFrame;
use crate::relay_proto::RelayReset;
use crate::relay_proto::RelayResume;
use crate::relay_proto::relay_message_frame;
#[cfg(test)]
use crate::server::ConnectionProcessor;
use crate::telemetry::ExecutorRegistration;
use crate::websocket_pong_watchdog::WEBSOCKET_PONG_TIMEOUT_REASON;
use tokio_util::task::TaskTracker;

#[path = "relay_writer.rs"]
mod writer;

pub(crate) use writer::OutgoingFrame;

const RELAY_MESSAGE_FRAME_VERSION: u32 = 1;
const MAX_ACTIVE_NOISE_RELAY_STREAMS: usize = 256;
const MAX_FAILED_NOISE_HANDSHAKES: usize = 8;
const NOISE_HANDSHAKE_FAILURE_COOLDOWN: Duration = Duration::from_secs(10);
const MAX_HARNESS_KEY_AUTHORIZATION_BYTES: usize = 4096;
const MAX_PENDING_HANDSHAKE_VALIDATIONS: usize = 32;
pub(crate) const HARNESS_KEY_VALIDATION_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_HANDSHAKE_DIAGNOSTICS_PER_MINUTE: usize = 100;
const HANDSHAKE_DIAGNOSTIC_WINDOW: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(crate) enum RendezvousDisconnectReason {
    PeerClose,
    ReadError,
    WriteError,
    PongTimeout,
    LocalShutdown,
}

impl RendezvousDisconnectReason {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::PeerClose => "peer_close",
            Self::ReadError => "read_error",
            Self::WriteError => "write_error",
            Self::PongTimeout => WEBSOCKET_PONG_TIMEOUT_REASON,
            Self::LocalShutdown => "local_shutdown",
        }
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(crate) enum RelayFrameBodyKind {
    Data,
    Ack,
    Resume,
    Reset,
    Heartbeat,
    Handshake,
}

impl RelayMessageFrame {
    pub(crate) fn data(
        stream_id: String,
        seq: u32,
        payload: Vec<u8>,
        trace: Option<W3cTraceContext>,
    ) -> Self {
        let (traceparent, tracestate) = trace
            .map(|trace| (trace.traceparent, trace.tracestate))
            .unwrap_or_default();
        Self {
            version: RELAY_MESSAGE_FRAME_VERSION,
            stream_id,
            traceparent,
            tracestate,
            body: Some(relay_message_frame::Body::Data(RelayData {
                seq,
                segment_index: 0,
                segment_count: 1,
                payload,
            })),
            ..Self::default()
        }
    }

    pub(crate) fn resume(stream_id: String) -> Self {
        Self {
            version: RELAY_MESSAGE_FRAME_VERSION,
            stream_id,
            body: Some(relay_message_frame::Body::Resume(RelayResume {
                next_seq: 0,
            })),
            ..Self::default()
        }
    }

    pub(crate) fn handshake(stream_id: String, payload: Vec<u8>) -> Self {
        Self {
            version: RELAY_MESSAGE_FRAME_VERSION,
            stream_id,
            body: Some(relay_message_frame::Body::Handshake(RelayHandshake {
                payload,
            })),
            ..Self::default()
        }
    }

    pub(crate) fn reset(stream_id: String, reason: String) -> Self {
        Self {
            version: RELAY_MESSAGE_FRAME_VERSION,
            stream_id,
            body: Some(relay_message_frame::Body::Reset(RelayReset { reason })),
            ..Self::default()
        }
    }

    pub(crate) fn validate(&self) -> Result<RelayFrameBodyKind, ExecServerError> {
        if self.version != RELAY_MESSAGE_FRAME_VERSION {
            return Err(ExecServerError::Protocol(format!(
                "unsupported relay message frame version {}",
                self.version
            )));
        }
        if self.stream_id.trim().is_empty() {
            return Err(ExecServerError::Protocol(
                "relay message frame is missing stream_id".to_string(),
            ));
        }
        match self.body.as_ref() {
            Some(relay_message_frame::Body::Data(data)) => {
                if data.segment_index != 0 || data.segment_count != 1 || data.payload.is_empty() {
                    return Err(ExecServerError::Protocol(
                        "relay data message frame is missing required fields".to_string(),
                    ));
                }
                Ok(RelayFrameBodyKind::Data)
            }
            Some(relay_message_frame::Body::AckFrame(_)) => Ok(RelayFrameBodyKind::Ack),
            Some(relay_message_frame::Body::Resume(_)) => Ok(RelayFrameBodyKind::Resume),
            Some(relay_message_frame::Body::Reset(reset)) => {
                if reset.reason.is_empty() {
                    return Err(ExecServerError::Protocol(
                        "relay reset message frame is missing reason".to_string(),
                    ));
                }
                Ok(RelayFrameBodyKind::Reset)
            }
            Some(relay_message_frame::Body::Heartbeat(_)) => Ok(RelayFrameBodyKind::Heartbeat),
            Some(relay_message_frame::Body::Handshake(handshake)) => {
                if handshake.payload.is_empty() {
                    return Err(ExecServerError::Protocol(
                        "relay handshake message frame is missing payload".to_string(),
                    ));
                }
                Ok(RelayFrameBodyKind::Handshake)
            }
            None => Err(ExecServerError::Protocol(
                "relay message frame is missing body".to_string(),
            )),
        }
    }

    pub(crate) fn into_data(self) -> Result<RelayData, ExecServerError> {
        let kind = self.validate()?;
        if kind != RelayFrameBodyKind::Data {
            return Err(ExecServerError::Protocol(
                "expected relay data message frame".to_string(),
            ));
        }
        match self.body {
            Some(relay_message_frame::Body::Data(data)) => Ok(data),
            _ => Err(ExecServerError::Protocol(
                "expected relay data message frame".to_string(),
            )),
        }
    }

    pub(crate) fn into_handshake_payload(self) -> Result<Vec<u8>, ExecServerError> {
        let kind = self.validate()?;
        if kind != RelayFrameBodyKind::Handshake {
            return Err(ExecServerError::Protocol(
                "expected relay handshake message frame".to_string(),
            ));
        }
        match self.body {
            Some(relay_message_frame::Body::Handshake(handshake)) => Ok(handshake.payload),
            _ => Err(ExecServerError::Protocol(
                "expected relay handshake message frame".to_string(),
            )),
        }
    }

    pub(crate) fn into_reset_reason(self) -> Option<String> {
        match self.body {
            Some(relay_message_frame::Body::Reset(reset)) if !reset.reason.is_empty() => {
                Some(reset.reason)
            }
            _ => None,
        }
    }
}

pub(crate) fn encode_relay_message_frame(frame: &RelayMessageFrame) -> Vec<u8> {
    frame.encode_to_vec()
}

pub(crate) fn decode_relay_message_frame(
    payload: &[u8],
) -> Result<RelayMessageFrame, ExecServerError> {
    RelayMessageFrame::decode(payload)
        .map_err(|err| ExecServerError::Protocol(format!("invalid relay message frame: {err}")))
}

pub(crate) fn jsonrpc_payload(message: &JSONRPCMessage) -> Result<Vec<u8>, ExecServerError> {
    serde_json::to_vec(message).map_err(ExecServerError::Json)
}

enum RelayEventSendError {
    IncomingClosed,
    WebSocketClosed,
}

async fn send_event_with_keepalive<T, E>(
    websocket: &mut T,
    keepalive: &mut tokio::time::Interval,
    incoming_tx: &mpsc::Sender<JsonRpcConnectionEvent>,
    event: JsonRpcConnectionEvent,
) -> Result<(), RelayEventSendError>
where
    T: Sink<Message, Error = E> + Unpin,
{
    let send = incoming_tx.send(event);
    tokio::pin!(send);
    loop {
        tokio::select! {
            result = &mut send => {
                return result.map_err(|_| RelayEventSendError::IncomingClosed);
            }
            _ = keepalive.tick() => {
                websocket
                    .send(Message::Ping(Vec::new().into()))
                    .await
                    .map_err(|_| RelayEventSendError::WebSocketClosed)?;
            }
        }
    }
}

pub(crate) fn harness_connection_from_websocket<T, E>(
    stream: T,
    connection_label: String,
) -> JsonRpcConnection
where
    T: Sink<Message, Error = E> + Stream<Item = Result<Message, E>> + Unpin + Send + 'static,
    E: std::fmt::Display + Send + 'static,
{
    let stream_id = Uuid::new_v4().to_string();
    let (outgoing_tx, mut outgoing_rx) = mpsc::channel(CHANNEL_CAPACITY);
    let (incoming_tx, incoming_rx) = mpsc::channel(CHANNEL_CAPACITY);
    let (disconnected_tx, disconnected_rx) = watch::channel(false);

    let websocket_task = tokio::spawn(async move {
        let mut websocket = stream;
        let reader_label = connection_label;
        let reader_stream_id = stream_id.clone();
        let resume = RelayMessageFrame::resume(stream_id.clone());
        if websocket
            .send(Message::Binary(encode_relay_message_frame(&resume).into()))
            .await
            .is_err()
        {
            let _ = disconnected_tx.send(true);
            return;
        }

        let mut keepalive = tokio::time::interval_at(
            tokio::time::Instant::now() + WEBSOCKET_KEEPALIVE_INTERVAL,
            WEBSOCKET_KEEPALIVE_INTERVAL,
        );
        keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut next_seq = 0u32;
        loop {
            tokio::select! {
                maybe_message = outgoing_rx.recv() => {
                    let Some(message) = maybe_message else {
                        break;
                    };
                    let payload = match jsonrpc_payload(&message) {
                        Ok(payload) => payload,
                        Err(err) => {
                            warn!("failed to serialize JSON-RPC payload for relay transport: {err}");
                            break;
                        }
                    };
                    let trace = match message {
                        JSONRPCMessage::Request(request) => request.trace,
                        JSONRPCMessage::Notification(_)
                        | JSONRPCMessage::Response(_)
                        | JSONRPCMessage::Error(_) => None,
                    };
                    let frame = RelayMessageFrame::data(stream_id.clone(), next_seq, payload, trace);
                    next_seq = next_seq.wrapping_add(1);
                    if websocket
                        .send(Message::Binary(encode_relay_message_frame(&frame).into()))
                        .await
                        .is_err()
                    {
                        let _ = disconnected_tx.send(true);
                        break;
                    }
                }
                _ = keepalive.tick() => {
                    if websocket.send(Message::Ping(Vec::new().into())).await.is_err() {
                        let _ = disconnected_tx.send(true);
                        break;
                    }
                }
                incoming_message = websocket.next() => {
                    match incoming_message {
                        Some(Ok(Message::Binary(payload))) => {
                            let frame = match decode_relay_message_frame(payload.as_ref()) {
                                Ok(frame) => frame,
                                Err(err) => {
                                    let _ = incoming_tx
                                        .send(JsonRpcConnectionEvent::MalformedMessage {
                                            reason: format!(
                                                "failed to parse relay message frame from {reader_label}: {err}"
                                            ),
                                        })
                                        .await;
                                    continue;
                                }
                            };
                            if frame.stream_id != reader_stream_id {
                                continue;
                            }
                            let kind = match frame.validate() {
                                Ok(kind) => kind,
                                Err(err) => {
                                    let _ = incoming_tx
                                        .send(JsonRpcConnectionEvent::MalformedMessage {
                                            reason: err.to_string(),
                                        })
                                        .await;
                                    continue;
                                }
                            };
                            match kind {
                                RelayFrameBodyKind::Data => match frame.into_data() {
                                    Ok(data) => {
                                        let message = serde_json::from_slice(&data.payload);
                                        if let Some(max_len) = client_inbound_message_exceeded_limit(
                                            message.as_ref(),
                                            data.payload.len(),
                                            MAX_CLIENT_INBOUND_REQUEST_LEN,
                                        ) {
                                            let _ = disconnected_tx.send(true);
                                            let _ = incoming_tx
                                                .send(JsonRpcConnectionEvent::Disconnected {
                                                    reason: Some(format!(
                                                        "relay JSON-RPC message from {reader_label} exceeds maximum length of {max_len} bytes"
                                                    )),
                                                })
                                                .await;
                                            break;
                                        }
                                        let message = match message {
                                            Ok(message) => message,
                                            Err(err) => {
                                                let _ = incoming_tx
                                                    .send(JsonRpcConnectionEvent::MalformedMessage {
                                                        reason: err.to_string(),
                                                    })
                                                    .await;
                                                continue;
                                            }
                                        };
                                        match send_event_with_keepalive(
                                            &mut websocket,
                                            &mut keepalive,
                                            &incoming_tx,
                                            JsonRpcConnectionEvent::message(message),
                                        )
                                        .await
                                        {
                                            Ok(()) => {}
                                            Err(RelayEventSendError::IncomingClosed) => break,
                                            Err(RelayEventSendError::WebSocketClosed) => {
                                                let _ = disconnected_tx.send(true);
                                                break;
                                            }
                                        }
                                    }
                                    Err(err) => {
                                        let _ = incoming_tx
                                            .send(JsonRpcConnectionEvent::MalformedMessage {
                                                reason: err.to_string(),
                                            })
                                            .await;
                                    }
                                },
                                RelayFrameBodyKind::Reset => {
                                    let _ = disconnected_tx.send(true);
                                    let _ = incoming_tx
                                        .send(JsonRpcConnectionEvent::Disconnected {
                                            reason: frame.into_reset_reason(),
                                        })
                                        .await;
                                    break;
                                }
                                RelayFrameBodyKind::Ack
                                | RelayFrameBodyKind::Resume
                                | RelayFrameBodyKind::Heartbeat
                                | RelayFrameBodyKind::Handshake => {}
                            }
                        }
                        Some(Ok(Message::Close(_))) | None => {
                            let _ = disconnected_tx.send(true);
                            let _ = incoming_tx
                                .send(JsonRpcConnectionEvent::Disconnected { reason: None })
                                .await;
                            break;
                        }
                        Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_))) => {}
                        Some(Ok(Message::Text(_))) => {
                            let _ = incoming_tx
                                .send(JsonRpcConnectionEvent::MalformedMessage {
                                    reason: "relay exec-server transport expects binary protobuf frames"
                                        .to_string(),
                                })
                                .await;
                        }
                        Some(Err(err)) => {
                            let _ = disconnected_tx.send(true);
                            let _ = incoming_tx
                                .send(JsonRpcConnectionEvent::Disconnected {
                                    reason: Some(format!(
                                        "failed to read relay websocket frame from {reader_label}: {err}"
                                    )),
                                })
                                .await;
                            break;
                        }
                    }
                }
            }
        }
    });

    JsonRpcConnection {
        outgoing_tx,
        incoming_rx,
        disconnected_rx,
        task_handles: vec![websocket_task],
        transport: JsonRpcTransport::Plain,
    }
}

/// Validates that a Noise-authenticated harness public key is authorized.
///
/// Implementations must consult an authority independent of rendezvous. The
/// exec-server invokes this after parsing the first IK message and before
/// opening an application transport.
pub(crate) trait HarnessKeyValidator: Send + Sync {
    fn validate_harness_key(
        &self,
        harness_public_key: &NoiseChannelPublicKey,
        authorization: &str,
        stream_id: Option<Uuid>,
    ) -> impl std::future::Future<Output = Result<(), ExecServerError>> + Send;
}

/// Serve authenticated virtual JSON-RPC streams over one executor websocket.
///
/// Parsing the first Noise message authenticates the harness key. Only a
/// successful registry check turns that pending handshake into a virtual stream.
#[tracing::instrument(level = "debug", skip_all, fields(noise_side = "executor"))]
pub(crate) async fn run_multiplexed_environment<T, E, V, H>(
    stream: T,
    handler: H,
    environment_id: String,
    executor_registration_id: String,
    identity: NoiseChannelIdentity,
    validator: V,
    admission: Option<InboundAdmission>,
) -> RendezvousDisconnectReason
where
    T: Sink<Message, Error = E> + Stream<Item = Result<Message, E>> + Unpin + Send + 'static,
    E: std::fmt::Display + Send + 'static,
    V: HarnessKeyValidator + Clone + 'static,
    H: NoiseStreamHandler,
{
    debug!(
        environment_id,
        executor_registration_id, "Noise executor relay details"
    );
    let executor_registration =
        ExecutorRegistration::new(environment_id.clone(), executor_registration_id.clone())
            .map(Arc::new);
    let (websocket_sink, mut websocket_stream) = stream.split();
    let (physical_outgoing_tx, physical_outgoing_rx) =
        mpsc::channel::<OutgoingFrame>(MAX_ACTIVE_NOISE_RELAY_STREAMS);
    let (closed_stream_tx, mut closed_stream_rx) =
        mpsc::channel::<ClosedNoiseVirtualStream>(MAX_ACTIVE_NOISE_RELAY_STREAMS);
    let (pong_tx, pong_rx) = mpsc::channel(1);
    // Use a separate writer so this loop never waits on the channel it drains.
    let mut physical_writer_task = AbortOnDropHandle::new(tokio::spawn(writer::run(
        websocket_sink,
        physical_outgoing_rx,
        pong_rx,
    )));
    let mut streams: HashMap<String, NoiseVirtualStream<H>> = HashMap::new();
    let mut pending_handshakes: HashMap<String, PendingHandshake> = HashMap::new();
    let mut validation_tasks: JoinSet<HarnessKeyValidationResult> = JoinSet::new();
    let stream_tasks = admission.as_ref().map(|_| TaskTracker::new());
    let shutdown = admission
        .as_ref()
        .map(|a| a.shutdown.clone())
        .unwrap_or_default();
    let mut failed_handshakes = 0usize;
    let mut handshake_cooldown_until = None;
    let mut next_validation_id = 0u64;
    let mut disconnect_reason = RendezvousDisconnectReason::LocalShutdown;
    let mut diagnostic_window = (Instant::now(), 0);
    let mut record_diagnostic =
        |stream_id: &str, reason, registry_status| match handshake_diagnostic_slot(
            &mut diagnostic_window,
            Instant::now(),
        ) {
            slot if slot < MAX_HANDSHAKE_DIAGNOSTICS_PER_MINUTE => record_handshake_diagnostic(
                &environment_id,
                &executor_registration_id,
                stream_id,
                reason,
                registry_status,
            ),
            MAX_HANDSHAKE_DIAGNOSTICS_PER_MINUTE => {
                let span = tracing::info_span!(
                    parent: None,
                    "codex.exec_server.noise_handshake_diagnostics_rate_limited",
                    noise_event = "handshake_diagnostics",
                    noise_outcome = "rate_limited",
                    noise_side = "executor",
                    environment_id,
                    executor_registration_id,
                );
                let _entered = span.enter();
                warn!(
                    target: "codex_otel.log_only",
                    noise_event = "handshake_diagnostics",
                    noise_outcome = "rate_limited",
                    noise_side = "executor",
                    environment_id,
                    executor_registration_id,
                    "Noise executor handshake diagnostics rate limited"
                );
            }
            _ => {}
        };

    loop {
        // Registry calls run separately so a slow check does not block the relay.
        let frame = tokio::select! {
            _ = shutdown.cancelled() => break,
            writer_result = &mut physical_writer_task => {
                match writer_result {
                    Ok(reason) => disconnect_reason = reason,
                    Err(error) => {
                        warn!("Noise multiplexed environment websocket writer failed: {error}");
                        disconnect_reason = RendezvousDisconnectReason::LocalShutdown;
                    }
                }
                break;
            }
            Some(closed_stream) = closed_stream_rx.recv() => {
                // A stream ID may have been reused before this writer exits.
                // Remove only the instance that sent the notification.
                if let Entry::Occupied(entry) = streams.entry(closed_stream.stream_id)
                    && entry.get().instance_id == closed_stream.instance_id
                {
                    let (stream_id, stream) = entry.remove_entry();
                    if stream.is_superseded() && streams.is_empty() && pending_handshakes.is_empty() {
                        break;
                    }
                    send_reset(&physical_outgoing_tx, stream_id);
                }
                continue;
            }
            validation_result = validation_tasks.join_next(), if !validation_tasks.is_empty() => {
                match validation_result {
                    Some(Ok(validation_result)) => {
                        // The stream ID may have been reused while validation ran.
                        let is_current = pending_handshakes
                            .get(&validation_result.stream_id)
                            .is_some_and(|pending| {
                                pending.validation_id == validation_result.validation_id
                            });
                        if !is_current {
                            continue;
                        }
                        let Some(pending) =
                            pending_handshakes.remove(&validation_result.stream_id)
                        else {
                            continue;
                        };
                        if let Err((reason, registry_status)) = validation_result.result {
                            // Validator errors may contain authorization details.
                            warn!(
                                noise_event = "authorization",
                                noise_outcome = "error",
                                noise_reason = "authorization_failed",
                                "Noise harness authorization failed"
                            );
                            debug!(
                                stream_id = validation_result.stream_id,
                                "Noise harness authorization failure details"
                            );
                            record_diagnostic(
                                &validation_result.stream_id,
                                reason,
                                registry_status,
                            );
                            // Authenticate the rejection so the harness can stop retrying.
                            if registry_status == Some(401)
                                && let Ok(response) = pending.handshake.reject_registry_authentication()
                            {
                                let frame = RelayMessageFrame::handshake(
                                    validation_result.stream_id,
                                    response,
                                );
                                let _ = physical_outgoing_tx.try_send(
                                    OutgoingFrame::control(encode_relay_message_frame(&frame)),
                                );
                            } else {
                                send_reset(&physical_outgoing_tx, validation_result.stream_id);
                            }
                            record_failed_handshake(
                                &mut failed_handshakes,
                                &mut handshake_cooldown_until,
                            );
                            continue;
                        }
                        if streams.len() >= MAX_ACTIVE_NOISE_RELAY_STREAMS {
                            warn!("Noise relay has too many active streams");
                            record_diagnostic(&validation_result.stream_id, "active_stream_limit", None);
                            send_reset(&physical_outgoing_tx, validation_result.stream_id);
                            continue;
                        }

                        // This is the only point where the responder completes
                        // IK and exposes a JSON-RPC stream: Noise authenticated
                        // the harness key and the registry authorized it.
                        let direct_harness_key = admission
                            .as_ref()
                            .map(|_| pending.handshake.initiator_public_key.clone());
                        let (transport, response) = match pending.handshake.complete() {
                            Ok(completed) => completed,
                            Err(error) => {
                                warn!("failed to complete Noise relay handshake: {error}");
                                record_diagnostic(&validation_result.stream_id, "handshake_completion", None);
                                send_reset(&physical_outgoing_tx, validation_result.stream_id);
                                record_failed_handshake(
                                    &mut failed_handshakes,
                                    &mut handshake_cooldown_until,
                                );
                                continue;
                            }
                        };
                        let response = RelayMessageFrame::handshake(
                            validation_result.stream_id.clone(),
                            response,
                        );
                        // Do not leave a half-open stream if the handshake reply
                        // cannot be queued immediately.
                        let frame = OutgoingFrame::control(encode_relay_message_frame(&response));
                        match physical_outgoing_tx.try_send(frame) {
                            Ok(()) => {}
                            Err(mpsc::error::TrySendError::Full(_)) => {
                                // Decline this stream before activation. Existing streams
                                // can still drain as soon as the socket becomes writable.
                                record_diagnostic(&validation_result.stream_id, "response_queue_full", None);
                                continue;
                            }
                            Err(mpsc::error::TrySendError::Closed(_)) => {
                                record_diagnostic(&validation_result.stream_id, "response_queue_closed", None);
                                break;
                            }
                        }
                        info!(
                            noise_event = "handshake",
                            noise_outcome = "ok",
                            "Noise executor handshake completed"
                        );
                        debug!(
                            stream_id = validation_result.stream_id,
                            active_streams = streams.len() + 1,
                            "Noise executor stream activated"
                        );
                        streams.insert(
                            validation_result.stream_id.clone(),
                            spawn_noise_virtual_stream(
                                ClosedNoiseVirtualStream { stream_id: validation_result.stream_id, instance_id: validation_result.validation_id },
                                stream_tasks.as_ref(),
                                handler.clone(),
                                physical_outgoing_tx.clone(),
                                closed_stream_tx.clone(),
                                transport,
                                NoiseStreamPeer {
                                    executor_registration: executor_registration.clone(),
                                    direct_harness_key,
                                },
                            ),
                        );
                        if let Some(admission) = &admission {
                            admission.authorized.notify_one();
                        }
                    }
                    Some(Err(error)) => {
                        warn!("Noise relay harness key validation task failed: {error}");
                        let stream_ids = pending_handshakes.keys().cloned().collect::<Vec<_>>();
                        pending_handshakes.clear();
                        for stream_id in stream_ids {
                            record_diagnostic(&stream_id, "validator_task_failed", None);
                            send_reset(&physical_outgoing_tx, stream_id);
                        }
                    }
                    None => {}
                }
                continue;
            }
            incoming_message = websocket_stream.next() => match incoming_message {
                Some(Ok(Message::Binary(payload))) => match decode_relay_message_frame(payload.as_ref()) {
                    Ok(frame) => frame,
                    Err(error) => {
                        warn!("dropping malformed Noise relay frame from harness: {error}");
                        continue;
                    }
                },
                Some(Ok(Message::Close(_))) | None => {
                    disconnect_reason = RendezvousDisconnectReason::PeerClose;
                    break;
                }
                Some(Ok(Message::Pong(_))) => {
                    let _ = pong_tx.try_send(());
                    continue;
                }
                Some(Ok(Message::Ping(_) | Message::Frame(_))) => continue,
                Some(Ok(Message::Text(_))) => {
                    warn!("dropping non-binary Noise relay frame from harness");
                    continue;
                }
                Some(Err(error)) => {
                    debug!("Noise multiplexed environment websocket read failed: {error}");
                    disconnect_reason = RendezvousDisconnectReason::ReadError;
                    break;
                }
            }
        };

        let kind = match frame.validate() {
            Ok(kind) => kind,
            Err(error) => {
                warn!("dropping invalid Noise relay frame: {error}");
                continue;
            }
        };
        let stream_id = frame.stream_id.clone();
        match kind {
            RelayFrameBodyKind::Handshake => {
                // Stop admitting work before parsing another hybrid handshake.
                // Existing streams and already-admitted validations keep running.
                if let Some(deadline) = handshake_cooldown_until {
                    if Instant::now() < deadline {
                        record_diagnostic(&stream_id, "cooldown", None);
                        send_reset(&physical_outgoing_tx, stream_id);
                        continue;
                    }
                    failed_handshakes = 0;
                    handshake_cooldown_until = None;
                }
                // Reject duplicate or busy streams before paying for a hybrid
                // handshake. Malformed attempts that reach cryptography are
                // covered by the connection-wide failure budget below.
                if streams.contains_key(&stream_id) {
                    record_diagnostic(&stream_id, "duplicate_active_stream", None);
                    send_reset(&physical_outgoing_tx, stream_id);
                    continue;
                }
                // Removing pending state makes the in-flight validation result stale.
                if pending_handshakes.remove(&stream_id).is_some() {
                    record_diagnostic(&stream_id, "duplicate_pending_stream", None);
                    send_reset(&physical_outgoing_tx, stream_id);
                    record_failed_handshake(&mut failed_handshakes, &mut handshake_cooldown_until);
                    continue;
                }
                if streams.len() >= MAX_ACTIVE_NOISE_RELAY_STREAMS {
                    warn!("Noise relay has too many active streams");
                    record_diagnostic(&stream_id, "active_stream_limit", None);
                    send_reset(&physical_outgoing_tx, stream_id);
                    continue;
                }
                if validation_tasks.len() >= MAX_PENDING_HANDSHAKE_VALIDATIONS {
                    warn!("Noise relay has too many pending harness key validations");
                    record_diagnostic(&stream_id, "pending_validation_limit", None);
                    send_reset(&physical_outgoing_tx, stream_id);
                    continue;
                }
                let handshake_permit = if let Some(admission) = &admission {
                    let Some(permit) = admission.budget.try_admit() else {
                        send_reset(&physical_outgoing_tx, stream_id);
                        continue;
                    };
                    Some(permit)
                } else {
                    None
                };
                let prologue =
                    noise_channel_prologue(&environment_id, &executor_registration_id, &stream_id);
                let request = match frame.into_handshake_payload() {
                    Ok(request) => request,
                    Err(error) => {
                        warn!("failed to read Noise relay handshake frame: {error}");
                        record_diagnostic(&stream_id, "handshake_frame", None);
                        send_reset(&physical_outgoing_tx, stream_id);
                        continue;
                    }
                };
                let mut pending =
                    match PendingResponderHandshake::read_request(&identity, &prologue, &request) {
                        Ok(pending) => pending,
                        Err(error) => {
                            warn!("failed to read Noise relay handshake request: {error}");
                            record_diagnostic(&stream_id, "handshake_request", None);
                            send_reset(&physical_outgoing_tx, stream_id);
                            record_failed_handshake(
                                &mut failed_handshakes,
                                &mut handshake_cooldown_until,
                            );
                            continue;
                        }
                    };

                // The authorization and authenticated harness key come from the
                // same encrypted IK message and are validated together.
                let authorization = match String::from_utf8(std::mem::take(&mut pending.payload)) {
                    Ok(authorization)
                        if authorization.len() <= MAX_HARNESS_KEY_AUTHORIZATION_BYTES =>
                    {
                        Some(authorization)
                    }
                    Ok(_) => {
                        warn!("Noise relay handshake authorization is too long");
                        record_diagnostic(&stream_id, "authorization_too_long", None);
                        None
                    }
                    Err(_) => {
                        warn!("Noise relay handshake authorization is not UTF-8");
                        record_diagnostic(&stream_id, "authorization_not_utf8", None);
                        None
                    }
                };
                let Some(authorization) = authorization else {
                    send_reset(&physical_outgoing_tx, stream_id);
                    record_failed_handshake(&mut failed_handshakes, &mut handshake_cooldown_until);
                    continue;
                };
                let harness_public_key = pending.initiator_public_key.clone();
                let validation_id = next_validation_id;
                next_validation_id += 1;
                pending_handshakes.insert(
                    stream_id.clone(),
                    PendingHandshake {
                        validation_id,
                        handshake: pending,
                    },
                );
                let validator = validator.clone();

                // Failed validation leaves no transport state. Preserve the
                // trusted registry status for request-scoped rejection handling.
                validation_tasks.spawn(async move {
                    let _handshake_permit = handshake_permit;
                    let result = match timeout(
                        HARNESS_KEY_VALIDATION_TIMEOUT,
                        validator.validate_harness_key(
                            &harness_public_key,
                            &authorization,
                            Uuid::parse_str(&stream_id).ok(),
                        ),
                    )
                    .await
                    {
                        Ok(result) => {
                            result.map_err(|error| classify_harness_key_validation_error(&error))
                        }
                        Err(_) => Err(("validation_timeout", None)),
                    };
                    HarnessKeyValidationResult {
                        stream_id,
                        validation_id,
                        result,
                    }
                });
            }
            RelayFrameBodyKind::Data => {
                // Removing pending state also makes any in-flight validation stale.
                let Some(stream) = streams.get_mut(&stream_id) else {
                    let canceled_pending_handshake =
                        pending_handshakes.remove(&stream_id).is_some();
                    if canceled_pending_handshake {
                        record_diagnostic(&stream_id, "data_before_handshake", None);
                    }
                    send_reset(&physical_outgoing_tx, stream_id);
                    if canceled_pending_handshake {
                        record_failed_handshake(
                            &mut failed_handshakes,
                            &mut handshake_cooldown_until,
                        );
                    }
                    continue;
                };
                let data = match frame.into_data() {
                    Ok(data) => data,
                    Err(_) if stream.is_superseded() => continue,
                    Err(error) => {
                        warn!("dropping malformed Noise relay data frame: {error}");
                        streams.remove(&stream_id);
                        send_reset(&physical_outgoing_tx, stream_id);
                        continue;
                    }
                };
                // Let the handler's close notification tear down a superseded stream.
                if let Err(error) = stream.receive_data(data)
                    && !stream.is_superseded()
                {
                    warn!("failed to process Noise relay payload: {error}");
                    streams.remove(&stream_id);
                    send_reset(&physical_outgoing_tx, stream_id);
                }
            }
            RelayFrameBodyKind::Reset => {
                if pending_handshakes.remove(&stream_id).is_some() {
                    // A reset can come from the harness or relay. Its reason is
                    // untrusted and does not tell us why the stream was closed.
                    record_diagnostic(&stream_id, "reset_pending_validation", None);
                }
                if let Some(stream) = streams.remove(&stream_id) {
                    // The reset reason is unauthenticated, so do not log it.
                    stream.disconnect();
                }
            }
            RelayFrameBodyKind::Ack
            | RelayFrameBodyKind::Resume
            | RelayFrameBodyKind::Heartbeat => {}
        }
    }

    for (_stream_id, stream) in streams {
        stream.disconnect();
    }
    // Reporters must not block on a closed physical connection while handlers drain.
    drop(closed_stream_rx);
    if let Some(stream_tasks) = stream_tasks {
        validation_tasks.shutdown().await;
        stream_tasks.close();
        stream_tasks.wait().await;
    }
    if !physical_writer_task.is_finished() {
        physical_writer_task.abort();
        let _ = physical_writer_task.await;
    }
    disconnect_reason
}

// Return the next slot in this window. The limit slot records a suppression
// marker; all later slots suppress diagnostics until the window resets.
fn handshake_diagnostic_slot(window: &mut (Instant, usize), now: Instant) -> usize {
    if now.duration_since(window.0) >= HANDSHAKE_DIAGNOSTIC_WINDOW {
        *window = (now, 0);
    }
    let slot = window.1;
    window.1 = (slot + 1).min(MAX_HANDSHAKE_DIAGNOSTICS_PER_MINUTE + 1);
    slot
}

/// Record bounded, non-secret context for an unfinished handshake.
fn record_handshake_diagnostic(
    environment_id: &str,
    executor_registration_id: &str,
    stream_id: &str,
    reason: &'static str,
    registry_status: Option<u16>,
) {
    // The peer controls stream_id. Never export unvalidated wire data.
    let stream_id = Uuid::parse_str(stream_id)
        .map(|id| id.to_string())
        .unwrap_or_else(|_| "invalid".to_string());
    let noise_outcome = if reason == "reset_pending_validation" {
        "reset_received"
    } else {
        "rejected"
    };
    // A separate span ends promptly even if the physical relay stays connected.
    let span = tracing::info_span!(
        parent: None,
        "codex.exec_server.noise_handshake_diagnostic",
        noise_event = "handshake",
        noise_outcome,
        noise_side = "executor",
        environment_id,
        executor_registration_id,
        stream_id,
        noise_reason = reason,
        registry_status = ?registry_status,
    );
    let _entered = span.enter();
    warn!(
        target: "codex_otel.log_only",
        noise_event = "handshake",
        noise_outcome,
        noise_side = "executor",
        noise_reason = reason,
        registry_status = ?registry_status,
        environment_id,
        executor_registration_id,
        stream_id,
        "Noise executor handshake diagnostic"
    );
}

/// Charge one failed authenticated-channel attempt to this physical relay.
///
/// Pause new handshakes after a small fixed budget without disconnecting
/// authenticated streams. In-flight validation failures do not extend the
/// cooldown, so they cannot indefinitely prevent new streams from connecting.
fn record_failed_handshake(
    failed_handshakes: &mut usize,
    handshake_cooldown_until: &mut Option<Instant>,
) {
    if handshake_cooldown_until.is_some() {
        return;
    }
    *failed_handshakes += 1;
    if *failed_handshakes >= MAX_FAILED_NOISE_HANDSHAKES {
        *handshake_cooldown_until = Some(Instant::now() + NOISE_HANDSHAKE_FAILURE_COOLDOWN);
        warn!("pausing Noise relay handshakes after repeated failures");
    }
}

/// Responder state held while registry authorization is pending.
struct PendingHandshake {
    validation_id: u64,
    handshake: PendingResponderHandshake,
}

/// `validation_id` prevents an old check from completing a reused `stream_id`.
struct HarnessKeyValidationResult {
    stream_id: String,
    validation_id: u64,
    result: Result<(), (&'static str, Option<u16>)>,
}

fn classify_harness_key_validation_error(error: &ExecServerError) -> (&'static str, Option<u16>) {
    match error {
        ExecServerError::ApplicationNetworkPolicy(_)
        | ExecServerError::EnvironmentRegistryRequest(
            codex_http_client::RouteAwareRequestError::Policy(_),
        ) => ("network_policy", None),
        ExecServerError::EnvironmentRegistryAuth(_) => ("registry_auth", None),
        ExecServerError::EnvironmentRegistryHttp { status, .. } => {
            ("registry_http", Some(status.as_u16()))
        }
        ExecServerError::EnvironmentRegistryRequest(error) if error.is_timeout() => {
            ("registry_request_timeout", None)
        }
        ExecServerError::EnvironmentRegistryRequest(_) => ("registry_request", None),
        ExecServerError::EnvironmentRegistryConfig(_) => ("registry_config", None),
        ExecServerError::Protocol(_) => ("validation_protocol", None),
        _ => ("validation_error", None),
    }
}

/// Queue a best-effort reset without blocking the shared websocket loop.
/// Reset reasons are relay control data and are not treated as trusted text.
fn send_reset(physical_outgoing_tx: &mpsc::Sender<OutgoingFrame>, stream_id: String) {
    let reset = RelayMessageFrame::reset(stream_id, NOISE_RELAY_RESET_REASON.to_string());
    let _ =
        physical_outgoing_tx.try_send(OutgoingFrame::control(encode_relay_message_frame(&reset)));
}

#[cfg(test)]
#[path = "relay_noise_tests.rs"]
mod noise_tests;

#[cfg(test)]
mod tests {
    use std::pin::Pin;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;
    use std::task::Context;
    use std::task::Poll;
    use std::time::Duration;

    use codex_exec_server_protocol::JSONRPCRequest;
    use codex_exec_server_protocol::JSONRPCResponse;
    use codex_exec_server_protocol::RequestId;
    use futures::Sink;
    use futures::Stream;
    use futures::channel::mpsc as futures_mpsc;
    use futures::task::AtomicWaker;
    use pretty_assertions::assert_eq;
    use tokio::net::TcpListener;
    use tokio::time::timeout;
    use tokio_tungstenite::WebSocketStream;
    use tokio_tungstenite::accept_async;
    use tokio_tungstenite::connect_async;
    use tokio_tungstenite::tungstenite::Message;

    use super::*;

    #[test]
    fn handshake_diagnostics_are_capped_per_window() {
        let start = Instant::now();
        let mut window = (start, 0);
        for slot in 0..MAX_HANDSHAKE_DIAGNOSTICS_PER_MINUTE {
            assert_eq!(handshake_diagnostic_slot(&mut window, start), slot);
        }
        assert_eq!(
            handshake_diagnostic_slot(&mut window, start),
            MAX_HANDSHAKE_DIAGNOSTICS_PER_MINUTE
        );
        assert_eq!(
            handshake_diagnostic_slot(&mut window, start),
            MAX_HANDSHAKE_DIAGNOSTICS_PER_MINUTE + 1
        );
        let next = start + HANDSHAKE_DIAGNOSTIC_WINDOW;
        for slot in 0..MAX_HANDSHAKE_DIAGNOSTICS_PER_MINUTE {
            assert_eq!(handshake_diagnostic_slot(&mut window, next), slot);
        }
        assert_eq!(
            handshake_diagnostic_slot(&mut window, next),
            MAX_HANDSHAKE_DIAGNOSTICS_PER_MINUTE
        );
        assert_eq!(
            handshake_diagnostic_slot(&mut window, next),
            MAX_HANDSHAKE_DIAGNOSTICS_PER_MINUTE + 1
        );
    }

    #[tokio::test]
    async fn harness_connection_sends_keepalive_and_receives_relay_data() -> anyhow::Result<()> {
        let (client_websocket, mut server_websocket) = websocket_pair().await?;
        let mut connection =
            harness_connection_from_websocket(client_websocket, "test".to_string());
        let stream_id = read_resume_stream_id(&mut server_websocket).await?;
        read_keepalive_ping(&mut server_websocket).await?;
        server_websocket
            .send(Message::Pong(b"keepalive".to_vec().into()))
            .await?;
        let message = test_jsonrpc_message();

        server_websocket
            .send(Message::Binary(
                encode_relay_message_frame(&RelayMessageFrame::data(
                    stream_id,
                    /*seq*/ 0,
                    jsonrpc_payload(&message)?,
                    /*trace*/ None,
                ))
                .into(),
            ))
            .await?;
        let Some(JsonRpcConnectionEvent::QueuedRequest { request, .. }) =
            timeout(Duration::from_secs(1), connection.incoming_rx.recv()).await?
        else {
            anyhow::bail!("expected a queued JSON-RPC request");
        };
        assert_eq!(JSONRPCMessage::Request(request), message);

        drop(connection);
        Ok(())
    }

    #[tokio::test]
    async fn harness_connection_rejects_oversized_request_and_accepts_large_response()
    -> anyhow::Result<()> {
        let (client_websocket, mut server_websocket) = websocket_pair().await?;
        let mut connection =
            harness_connection_from_websocket(client_websocket, "test".to_string());
        let stream_id = read_resume_stream_id(&mut server_websocket).await?;
        let response = JSONRPCMessage::Response(JSONRPCResponse {
            id: RequestId::Integer(1),
            result: serde_json::json!({
                "padding": "x".repeat(MAX_CLIENT_INBOUND_REQUEST_LEN),
            }),
        });

        server_websocket
            .send(Message::Binary(
                encode_relay_message_frame(&RelayMessageFrame {
                    version: RELAY_MESSAGE_FRAME_VERSION,
                    stream_id: stream_id.clone(),
                    body: Some(relay_message_frame::Body::Data(RelayData {
                        seq: 0,
                        segment_index: 0,
                        segment_count: 1,
                        payload: jsonrpc_payload(&response)?,
                    })),
                    ..RelayMessageFrame::default()
                })
                .into(),
            ))
            .await?;
        assert!(matches!(
            timeout(Duration::from_secs(1), connection.incoming_rx.recv()).await?,
            Some(JsonRpcConnectionEvent::Message(actual)) if actual == response
        ));

        let request = JSONRPCMessage::Request(JSONRPCRequest {
            id: RequestId::Integer(2),
            method: "network/policyRequest".to_string(),
            params: Some(serde_json::json!({
                "padding": "x".repeat(MAX_CLIENT_INBOUND_REQUEST_LEN),
            })),
            trace: None,
        });
        server_websocket
            .send(Message::Binary(
                encode_relay_message_frame(&RelayMessageFrame {
                    version: RELAY_MESSAGE_FRAME_VERSION,
                    stream_id,
                    body: Some(relay_message_frame::Body::Data(RelayData {
                        seq: 1,
                        segment_index: 0,
                        segment_count: 1,
                        payload: jsonrpc_payload(&request)?,
                    })),
                    ..RelayMessageFrame::default()
                })
                .into(),
            ))
            .await?;
        assert!(matches!(
            timeout(Duration::from_secs(1), connection.incoming_rx.recv()).await?,
            Some(JsonRpcConnectionEvent::Disconnected { reason: Some(reason) })
                if reason == format!(
                    "relay JSON-RPC message from test exceeds maximum length of {MAX_CLIENT_INBOUND_REQUEST_LEN} bytes"
                )
        ));

        drop(connection);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn multiplexed_environment_sends_keepalive_and_cancels_blocked_writer()
    -> anyhow::Result<()> {
        let (client_websocket, control, mut outbound_rx) =
            ControlledWebSocket::new(/*write_ready*/ true);
        let runtime_paths = crate::ExecServerRuntimeOptions::new(
            std::env::current_exe()?,
            /*codex_linux_sandbox_exe*/ None,
        )
        .map_err(anyhow::Error::from)?;
        let environment_task = tokio::spawn(run_multiplexed_environment(
            client_websocket,
            ConnectionProcessor::new(runtime_paths),
            "test-environment".to_string(),
            "test-registration".to_string(),
            NoiseChannelIdentity::generate()?,
            AllowHarnessKeyValidator,
            /*admission*/ None,
        ));

        assert!(matches!(outbound_rx.next().await, Some(Message::Ping(_))));
        control.set_write_blocked();
        control.send_inbound(Message::Pong(Vec::new().into()))?;
        control.wait_for_blocked_write().await?;

        environment_task.abort();
        let _ = environment_task.await;
        assert_eq!(
            timeout(Duration::from_millis(1), outbound_rx.next()).await?,
            None
        );
        Ok(())
    }

    #[derive(Clone)]
    struct AllowHarnessKeyValidator;

    impl HarnessKeyValidator for AllowHarnessKeyValidator {
        async fn validate_harness_key(
            &self,
            _harness_public_key: &NoiseChannelPublicKey,
            _authorization: &str,
            _stream_id: Option<Uuid>,
        ) -> Result<(), ExecServerError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn send_event_with_keepalive_pings_while_incoming_queue_is_full() -> anyhow::Result<()> {
        let (mut websocket, _control, mut outbound_rx) =
            ControlledWebSocket::new(/*write_ready*/ true);
        let (incoming_tx, mut incoming_rx) = mpsc::channel(/*buffer*/ 1);
        let message = test_jsonrpc_message();
        let expected_message = message.clone();
        incoming_tx
            .send(JsonRpcConnectionEvent::MalformedMessage {
                reason: "first".to_string(),
            })
            .await?;
        let mut keepalive = tokio::time::interval_at(
            tokio::time::Instant::now() + WEBSOCKET_KEEPALIVE_INTERVAL,
            WEBSOCKET_KEEPALIVE_INTERVAL,
        );
        keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        let send_task = tokio::spawn(async move {
            send_event_with_keepalive(
                &mut websocket,
                &mut keepalive,
                &incoming_tx,
                JsonRpcConnectionEvent::Message(message),
            )
            .await
        });

        assert!(matches!(
            timeout(Duration::from_secs(1), outbound_rx.next()).await?,
            Some(Message::Ping(_))
        ));
        assert!(matches!(
            incoming_rx.recv().await,
            Some(JsonRpcConnectionEvent::MalformedMessage { reason }) if reason == "first"
        ));
        assert!(matches!(
            timeout(Duration::from_secs(1), send_task).await??,
            Ok(())
        ));
        assert!(matches!(
            incoming_rx.recv().await,
            Some(JsonRpcConnectionEvent::Message(actual)) if actual == expected_message
        ));
        Ok(())
    }

    #[tokio::test]
    async fn harness_connection_reports_text_frames_as_malformed() -> anyhow::Result<()> {
        let (client_websocket, mut server_websocket) = websocket_pair().await?;
        let mut connection =
            harness_connection_from_websocket(client_websocket, "test".to_string());

        read_resume_stream_id(&mut server_websocket).await?;
        server_websocket.send(Message::Text("nope".into())).await?;
        assert!(matches!(
            timeout(Duration::from_secs(1), connection.incoming_rx.recv()).await?,
            Some(JsonRpcConnectionEvent::MalformedMessage { reason })
                if reason == "relay exec-server transport expects binary protobuf frames"
        ));

        drop(connection);
        Ok(())
    }

    #[tokio::test]
    async fn harness_connection_reports_server_close() -> anyhow::Result<()> {
        let (client_websocket, mut server_websocket) = websocket_pair().await?;
        let mut connection =
            harness_connection_from_websocket(client_websocket, "test".to_string());

        read_resume_stream_id(&mut server_websocket).await?;
        server_websocket.close(None).await?;
        assert!(matches!(
            timeout(Duration::from_secs(1), connection.incoming_rx.recv()).await?,
            Some(JsonRpcConnectionEvent::Disconnected { reason: None })
        ));

        drop(connection);
        Ok(())
    }

    // Keep the first keepalive tick from racing the data frame into the blocked sink.
    #[tokio::test(start_paused = true)]
    async fn harness_connection_keeps_outbound_frame_while_send_is_backpressured()
    -> anyhow::Result<()> {
        let (websocket, control, mut outbound_rx) =
            ControlledWebSocket::new(/*write_ready*/ true);
        let mut connection = harness_connection_from_websocket(websocket, "test".to_string());
        let Message::Binary(resume_payload) = timeout(Duration::from_secs(1), outbound_rx.next())
            .await?
            .expect("resume frame")
        else {
            anyhow::bail!("expected relay resume frame");
        };
        let stream_id = decode_relay_message_frame(resume_payload.as_ref())?.stream_id;
        let message = test_jsonrpc_message();

        control.set_write_blocked();
        connection.outgoing_tx.send(message.clone()).await?;
        control.wait_for_blocked_write().await?;
        control.send_inbound(Message::Pong(b"check".to_vec().into()))?;
        assert!(
            timeout(Duration::from_millis(50), connection.incoming_rx.recv())
                .await
                .is_err()
        );

        control.set_write_ready();
        let Message::Binary(data_payload) = timeout(Duration::from_secs(1), outbound_rx.next())
            .await?
            .expect("data frame")
        else {
            anyhow::bail!("expected relay data frame");
        };
        let frame = decode_relay_message_frame(data_payload.as_ref())?;
        assert_eq!(frame.stream_id, stream_id);
        assert_eq!(
            serde_json::from_slice::<JSONRPCMessage>(&frame.into_data()?.payload)?,
            message
        );
        drop(connection);
        Ok(())
    }

    async fn websocket_pair() -> anyhow::Result<(
        WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
        WebSocketStream<tokio::net::TcpStream>,
    )> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let websocket_url = format!("ws://{}", listener.local_addr()?);
        let server_task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await?;
            accept_async(stream).await.map_err(anyhow::Error::from)
        });
        let (client_websocket, _) = connect_async(websocket_url).await?;
        let server_websocket = server_task.await??;
        Ok((client_websocket, server_websocket))
    }

    async fn read_resume_stream_id(
        websocket: &mut WebSocketStream<tokio::net::TcpStream>,
    ) -> anyhow::Result<String> {
        let message = timeout(Duration::from_secs(1), websocket.next())
            .await?
            .expect("websocket should stay open")?;
        let Message::Binary(payload) = message else {
            anyhow::bail!("expected relay resume frame, got {message:?}");
        };
        let frame = decode_relay_message_frame(payload.as_ref())?;
        assert_eq!(frame.validate()?, RelayFrameBodyKind::Resume);
        Ok(frame.stream_id)
    }

    async fn read_keepalive_ping(
        websocket: &mut WebSocketStream<tokio::net::TcpStream>,
    ) -> anyhow::Result<()> {
        loop {
            let Some(message) = timeout(Duration::from_secs(1), websocket.next()).await? else {
                anyhow::bail!("websocket closed before keepalive ping");
            };
            match message? {
                Message::Ping(_) => return Ok(()),
                Message::Binary(_) | Message::Text(_) | Message::Pong(_) | Message::Frame(_) => {}
                Message::Close(_) => anyhow::bail!("websocket closed before keepalive ping"),
            }
        }
    }

    fn test_jsonrpc_message() -> JSONRPCMessage {
        JSONRPCMessage::Request(JSONRPCRequest {
            id: RequestId::Integer(1),
            method: "test".to_string(),
            params: None,
            trace: None,
        })
    }

    struct ControlledWebSocket {
        inbound_rx: futures_mpsc::UnboundedReceiver<Result<Message, std::convert::Infallible>>,
        outbound_tx: futures_mpsc::UnboundedSender<Message>,
        write_ready: Arc<AtomicBool>,
        write_blocked: Arc<AtomicBool>,
        write_blocked_waker: Arc<AtomicWaker>,
        write_waker: Arc<AtomicWaker>,
    }

    struct ControlledWebSocketHandle {
        inbound_tx: futures_mpsc::UnboundedSender<Result<Message, std::convert::Infallible>>,
        write_ready: Arc<AtomicBool>,
        write_blocked: Arc<AtomicBool>,
        write_blocked_waker: Arc<AtomicWaker>,
        write_waker: Arc<AtomicWaker>,
    }

    impl ControlledWebSocket {
        fn new(
            write_ready: bool,
        ) -> (
            Self,
            ControlledWebSocketHandle,
            futures_mpsc::UnboundedReceiver<Message>,
        ) {
            let (inbound_tx, inbound_rx) = futures_mpsc::unbounded();
            let (outbound_tx, outbound_rx) = futures_mpsc::unbounded();
            let write_ready = Arc::new(AtomicBool::new(write_ready));
            let write_blocked = Arc::new(AtomicBool::new(false));
            let write_blocked_waker = Arc::new(AtomicWaker::new());
            let write_waker = Arc::new(AtomicWaker::new());
            (
                Self {
                    inbound_rx,
                    outbound_tx,
                    write_ready: Arc::clone(&write_ready),
                    write_blocked: Arc::clone(&write_blocked),
                    write_blocked_waker: Arc::clone(&write_blocked_waker),
                    write_waker: Arc::clone(&write_waker),
                },
                ControlledWebSocketHandle {
                    inbound_tx,
                    write_ready,
                    write_blocked,
                    write_blocked_waker,
                    write_waker,
                },
                outbound_rx,
            )
        }
    }

    impl ControlledWebSocketHandle {
        fn send_inbound(&self, message: Message) -> anyhow::Result<()> {
            self.inbound_tx
                .unbounded_send(Ok(message))
                .map_err(anyhow::Error::from)
        }

        fn set_write_blocked(&self) {
            self.write_ready.store(false, Ordering::Release);
        }

        fn set_write_ready(&self) {
            self.write_ready.store(true, Ordering::Release);
            self.write_waker.wake();
        }

        async fn wait_for_blocked_write(&self) -> anyhow::Result<()> {
            timeout(
                Duration::from_secs(1),
                futures::future::poll_fn(|cx| {
                    if self.write_blocked.load(Ordering::Acquire) {
                        Poll::Ready(())
                    } else {
                        self.write_blocked_waker.register(cx.waker());
                        Poll::Pending
                    }
                }),
            )
            .await?;
            Ok(())
        }
    }

    impl Sink<Message> for ControlledWebSocket {
        type Error = std::convert::Infallible;

        fn poll_ready(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            if self.write_ready.load(Ordering::Acquire) {
                Poll::Ready(Ok(()))
            } else {
                self.write_blocked.store(true, Ordering::Release);
                self.write_blocked_waker.wake();
                self.write_waker.register(cx.waker());
                Poll::Pending
            }
        }

        fn start_send(self: Pin<&mut Self>, item: Message) -> Result<(), Self::Error> {
            self.outbound_tx
                .unbounded_send(item)
                .expect("test outbound receiver should stay open");
            Ok(())
        }

        fn poll_flush(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn poll_close(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }
    }

    impl Stream for ControlledWebSocket {
        type Item = Result<Message, std::convert::Infallible>;

        fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            Pin::new(&mut self.inbound_rx).poll_next(cx)
        }
    }
}
