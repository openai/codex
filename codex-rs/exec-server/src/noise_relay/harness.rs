//! Harness side of the Noise relay.
//!
//! The rendezvous service routes frames by `stream_id`, but does not authenticate
//! the executor or see JSON-RPC plaintext. We claim a stream, complete hybrid IK
//! against the registry-provided executor key, and then expose the result as a
//! normal `JsonRpcConnection`. Outbound JSON-RPC is framed and split into Noise
//! records; inbound records are reordered before decryption and reassembly.

use futures::FutureExt;
use futures::Sink;
use futures::SinkExt;
use futures::Stream;
use futures::StreamExt;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::sync::watch;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Error as WebSocketError;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::error::ProtocolError;
use tracing::Instrument;
use tracing::debug;
use tracing::info;
use tracing::warn;
use uuid::Uuid;

use crate::ExecServerError;
use crate::connection::CHANNEL_CAPACITY;
use crate::connection::JsonRpcConnection;
use crate::connection::JsonRpcConnectionEvent;
use crate::connection::JsonRpcTransport;
use crate::connection::WEBSOCKET_KEEPALIVE_INTERVAL;
use crate::noise_channel::InitiatorHandshake;
use crate::noise_channel::NoiseChannelError;
use crate::noise_channel::NoiseChannelIdentity;
use crate::noise_channel::NoiseChannelPublicKey;
use crate::noise_channel::NoiseTransport;
use crate::noise_channel::noise_channel_prologue;
use crate::noise_relay::message_framing::ClientJsonRpcMessageDecoder;
use crate::noise_relay::message_framing::JsonRpcMessageDecoder;
use crate::noise_relay::message_framing::NOISE_RECORD_PLAINTEXT_LEN;
use crate::noise_relay::message_framing::frame_jsonrpc_message;
use crate::noise_relay::ordered_ciphertext::OrderedCiphertextFrames;
use crate::noise_relay::take_next_sequence;
use crate::relay::RelayFrameBodyKind;
use crate::relay::decode_relay_message_frame;
use crate::relay::encode_relay_message_frame;
use crate::relay_proto::RelayData;
use crate::relay_proto::RelayMessageFrame;
use crate::websocket_pong_watchdog::WEBSOCKET_PONG_TIMEOUT;
use crate::websocket_pong_watchdog::WEBSOCKET_PONG_TIMEOUT_REASON;
use crate::websocket_pong_watchdog::WebSocketPongWatchdog;

#[path = "harness_diagnostics.rs"]
mod diagnostics;
use diagnostics::TransportExitReason;
use diagnostics::WebsocketWriteError;

/// Values that bind one harness websocket to the intended executor registration.
///
/// These fields all come from the same registry response. Keeping them together
/// makes that relationship visible at the call site and avoids mixing up the
/// several string and key arguments used to start the handshake.
pub(crate) struct NoiseHarnessConnectionArgs {
    pub(crate) connection_label: String,
    pub(crate) environment_id: String,
    pub(crate) executor_registration_id: String,
    pub(crate) identity: NoiseChannelIdentity,
    pub(crate) responder_public_key: NoiseChannelPublicKey,
    pub(crate) harness_key_authorization: String,
}

/// One Noise-backed JSON-RPC connection plus a signal that its authenticated
/// transport is ready for application messages.
pub(crate) struct NoiseHarnessConnection {
    pub(crate) connection: JsonRpcConnection,
    pub(crate) handshake_ready: oneshot::Receiver<Result<(), ExecServerError>>,
    pub(crate) stream_id: String,
    pub(crate) handshake_started: Instant,
}

// Reset frames are cleartext relay control and are not authenticated by Noise.
// Preserve the availability signal while replacing attacker-controlled reason
// text before it reaches disconnect diagnostics.
const NOISE_RELAY_RESET_DISCONNECT_REASON: &str = "Noise relay stream reset";
// Give a Pong already queued behind data a bounded chance to reach the reader.
const MAX_FRAMES_DRAINED_AFTER_PONG_DEADLINE: usize = 32;

/// Adapt one harness rendezvous websocket and expose when hybrid IK completes.
///
/// Callers that send application messages immediately after opening the
/// websocket must await handshake_ready first. Dropping that receiver keeps
/// the legacy fire-and-forget behavior for existing connection owners.
pub(crate) fn noise_harness_connection_from_websocket_with_readiness<T>(
    stream: T,
    args: NoiseHarnessConnectionArgs,
) -> NoiseHarnessConnection
where
    T: Sink<Message, Error = WebSocketError>
        + Stream<Item = Result<Message, WebSocketError>>
        + Unpin
        + Send
        + 'static,
{
    let NoiseHarnessConnectionArgs {
        connection_label,
        environment_id,
        executor_registration_id,
        identity,
        responder_public_key,
        harness_key_authorization,
    } = args;
    let stream_id = Uuid::new_v4().to_string();
    let connection_stream_id = stream_id.clone();
    let handshake_started = Instant::now();
    let (outgoing_tx, mut outgoing_rx) = mpsc::channel(CHANNEL_CAPACITY);
    let (incoming_tx, incoming_rx) = mpsc::channel(CHANNEL_CAPACITY);
    let (disconnected_tx, disconnected_rx) = watch::channel(false);
    let (handshake_ready_tx, handshake_ready_rx) = oneshot::channel();
    let stream_span = tracing::debug_span!("noise_relay.stream", noise_side = "harness", stream_id);
    debug!(
        environment_id,
        executor_registration_id, stream_id, "Noise harness relay details"
    );

    let websocket_task = tokio::spawn(async move {
        let mut handshake_ready_tx = Some(handshake_ready_tx);
        let mut websocket = stream;
        let record_handshake_failure = |reason: &'static str| {
            tracing::event!(
                name: "codex.exec_server.noise_handshake_failed",
                target: "codex_otel.trace_safe",
                tracing::Level::WARN,
                event.name = "codex.exec_server.noise_handshake_failed",
                noise_event = "handshake",
                noise_outcome = "failed",
                noise_side = "harness",
                noise_reason = reason,
                elapsed_ms = handshake_started.elapsed().as_millis() as u64,
                environment_id,
                executor_registration_id,
                stream_id,
            );
        };

        // Dropping the readiness sender signals a retryable disconnect. Report
        // malformed handshakes explicitly so callers stop retrying the same peer.
        let mut fail_protocol = |kind, reason: String| {
            record_handshake_failure(kind);
            send_disconnected(&incoming_tx, &disconnected_tx, reason.clone());
            if let Some(ready) = handshake_ready_tx.take() {
                let _ = ready.send(Err(ExecServerError::Protocol(reason)));
            }
        };

        // Bind the Noise transcript to the exact environment registration and
        // virtual relay stream before emitting any handshake bytes. A captured
        // handshake cannot be spliced onto a different routed connection.
        let prologue =
            noise_channel_prologue(&environment_id, &executor_registration_id, &stream_id);
        let (initiator_handshake, request) = match InitiatorHandshake::start(
            &identity,
            &responder_public_key,
            &prologue,
            harness_key_authorization.as_bytes(),
        ) {
            Ok(handshake) => handshake,
            Err(error) => {
                fail_protocol(
                    "handshake_start",
                    format!("failed to start Noise relay handshake: {error}"),
                );
                return;
            }
        };

        // Resume claims the stream ID at rendezvous; Handshake carries the
        // opaque first IK message. No JSON-RPC data is sent before the
        // responder proves possession of the pinned static key.
        let resume = RelayMessageFrame::resume(stream_id.clone());
        let handshake = RelayMessageFrame::handshake(stream_id.clone(), request);
        if websocket
            .send(Message::Binary(encode_relay_message_frame(&resume).into()))
            .await
            .is_err()
            || websocket
                .send(Message::Binary(
                    encode_relay_message_frame(&handshake).into(),
                ))
                .await
                .is_err()
        {
            record_handshake_failure("websocket_write");
            let _ = disconnected_tx.send(true);
            return;
        }

        // During the handshake, ignore unrelated routed streams and control
        // frames, but reject data on our stream. Accepting early data would
        // create a plaintext or unauthenticated application path.
        let mut transport = loop {
            let Some(incoming_message) = websocket.next().await else {
                record_handshake_failure("websocket_ended");
                send_disconnected(
                    &incoming_tx,
                    &disconnected_tx,
                    "Noise relay websocket ended during handshake".to_string(),
                );
                return;
            };
            let message = match incoming_message {
                Ok(Message::Binary(payload)) => payload,
                Ok(Message::Close(_)) => {
                    record_handshake_failure("websocket_close");
                    send_disconnected(
                        &incoming_tx,
                        &disconnected_tx,
                        "Noise relay websocket received close frame during handshake".to_string(),
                    );
                    return;
                }
                Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_)) => continue,
                Ok(Message::Text(_)) => {
                    fail_protocol(
                        "unexpected_text",
                        "Noise relay transport expects binary protobuf frames".to_string(),
                    );
                    return;
                }
                Err(error) => {
                    let kind = websocket_read_error_reason(&error);
                    let reason = format!("failed to read Noise relay websocket from {connection_label}: {kind}");
                    match error {
                        WebSocketError::Io(_)
                        | WebSocketError::ConnectionClosed
                        | WebSocketError::AlreadyClosed
                        | WebSocketError::Protocol(
                            ProtocolError::ResetWithoutClosingHandshake | ProtocolError::HandshakeIncomplete,
                        ) => {
                            record_handshake_failure(kind);
                            send_disconnected(&incoming_tx, &disconnected_tx, reason);
                        }
                        _ => fail_protocol(kind, reason),
                    }
                    return;
                }
            };
            let frame = match decode_relay_message_frame(message.as_ref()) {
                Ok(frame) => frame,
                Err(error) => {
                    fail_protocol(
                        "invalid_frame",
                        format!("failed to parse Noise relay frame: {error}"),
                    );
                    return;
                }
            };
            if frame.stream_id != stream_id {
                debug!("Noise relay ignored frame for unrelated stream during handshake");
                continue;
            }
            match frame.validate() {
                Ok(RelayFrameBodyKind::Handshake) => {
                    let response = match frame.into_handshake_payload() {
                        Ok(response) => response,
                        Err(error) => {
                            fail_protocol(
                                "invalid_response",
                                format!("invalid Noise relay handshake response: {error}"),
                            );
                            return;
                        }
                    };
                    match initiator_handshake.finish(&response) {
                        Ok(transport) => {
                            info!(
                                target: "codex_otel.trace_safe",
                                noise_event = "handshake",
                                noise_outcome = "ok",
                                noise_side = "harness",
                                elapsed_ms = handshake_started.elapsed().as_millis() as u64,
                                environment_id,
                                executor_registration_id,
                                stream_id,
                                "Noise harness handshake completed"
                            );
                            if let Some(handshake_ready_tx) = handshake_ready_tx.take() {
                                let _ = handshake_ready_tx.send(Ok(()));
                            }
                            break transport;
                        }
                        Err(NoiseChannelError::RegistryAuthenticationRejected) => {
                            record_handshake_failure("registry_authentication_rejected");
                            if let Some(handshake_ready_tx) = handshake_ready_tx.take() {
                                let _ = handshake_ready_tx.send(Err(ExecServerError::EnvironmentRegistryAuth(
                                    "executor credentials rejected".to_string(),
                                )));
                            }
                            send_disconnected(&incoming_tx, &disconnected_tx,
                                "environment registry rejected executor credentials".to_string());
                            return;
                        }
                        Err(error) => {
                            fail_protocol(
                                "handshake_finish",
                                format!("Noise relay handshake failed: {error}"),
                            );
                            return;
                        }
                    }
                }
                Ok(RelayFrameBodyKind::Reset) => {
                    record_handshake_failure("relay_reset");
                    send_disconnected(
                        &incoming_tx,
                        &disconnected_tx,
                        NOISE_RELAY_RESET_DISCONNECT_REASON.to_string(),
                    );
                    return;
                }
                Ok(
                    RelayFrameBodyKind::Ack
                    | RelayFrameBodyKind::Resume
                    | RelayFrameBodyKind::Heartbeat,
                ) => {}
                Ok(RelayFrameBodyKind::Data) | Err(_) => {
                    fail_protocol(
                        "unexpected_frame",
                        "Noise relay received data before handshake completion".to_string(),
                    );
                    return;
                }
            }
        };

        // After the handshake, each relay sequence maps to exactly one Noise
        // transport record. Outbound records are encrypted once; inbound
        // records are reordered and deduplicated before decryption.
        let mut websocket = websocket.peekable();
        let mut next_outbound_seq = 0u32;
        let mut inbound_ciphertexts = OrderedCiphertextFrames::default();
        let mut inbound_decoder = JsonRpcMessageDecoder::client();
        let mut keepalive = tokio::time::interval_at(
            tokio::time::Instant::now() + WEBSOCKET_KEEPALIVE_INTERVAL,
            WEBSOCKET_KEEPALIVE_INTERVAL,
        );
        keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut pong_watchdog = WebSocketPongWatchdog::new(WEBSOCKET_PONG_TIMEOUT);
        let pong_deadline = tokio::time::sleep(WEBSOCKET_PONG_TIMEOUT);
        tokio::pin!(pong_deadline);
        // Keep one framed message as a cursor. Sending one Noise record per loop
        // creates a scheduling point for keepalive and inbound control frames
        // without splitting the WebSocket reader and writer.
        let mut pending_outbound = None;
        let mut force_incoming = false;
        let mut frames_drained_after_pong_deadline = 0usize;
        let connected_at = Instant::now();
        let mut last_read_at = connected_at;
        let mut last_write_at = connected_at;
        let mut write_started_at = None;
        let mut write_kind = "none";
        let mut records_written = 0_u64;
        let mut frames_read = 0_u64;
        let mut read_reason = "none";
        let mut messages_dequeued = 0_u64;
        let mut messages_written = 0_u64;
        let mut pending_request: Option<(tracing::Span, Instant)> = None;
        let mut heartbeat = diagnostics::HeartbeatDiagnostics::default();
        let exit_reason = 'relay: loop {
            // Consume a due tick before the always-ready record arm below can win
            // another select iteration and postpone the keepalive.
            if pong_watchdog.deadline().is_none()
                && keepalive.tick().now_or_never().is_some()
            {
                write_started_at = Some(Instant::now());
                write_kind = "keepalive";
                if let Err(error) = send_keepalive_ping(
                    &mut websocket,
                    &mut pong_watchdog,
                    pong_deadline.as_mut(),
                )
                .await
                {
                    warn!("failed to write Noise relay keepalive ping: {error}");
                    break error.exit_reason();
                }
                last_write_at = Instant::now();
                write_started_at = None;
                heartbeat.record(diagnostics::HeartbeatProgress::PingWritten, &stream_id);
                frames_drained_after_pong_deadline = 0;
                continue;
            }

            let pong_deadline_expired = pong_watchdog
                .deadline()
                .is_some_and(|deadline| tokio::time::Instant::now() >= deadline);
            // After expiry, inspect only frames already queued. Forcing the peeked
            // item through next() makes the 32-frame grace deterministic.
            if pong_deadline_expired && !force_incoming {
                if frames_drained_after_pong_deadline
                    < MAX_FRAMES_DRAINED_AFTER_PONG_DEADLINE
                    && std::pin::Pin::new(&mut websocket)
                        .peek()
                        .now_or_never()
                        .is_some()
                {
                    force_incoming = true;
                } else {
                    let _ = incoming_tx.try_send(JsonRpcConnectionEvent::Disconnected {
                        reason: Some(WEBSOCKET_PONG_TIMEOUT_REASON.to_string()),
                    });
                    break TransportExitReason::PongTimeout;
                }
            }

            // While a Pong is outstanding, drain already-queued inbound traffic
            // before the next fragment so a queued Pong cannot sit behind writes.
            if !force_incoming
                && pong_watchdog.deadline().is_some()
                && pending_outbound.is_some()
                && std::pin::Pin::new(&mut websocket)
                    .peek()
                    .now_or_never()
                    .is_some()
            {
                force_incoming = true;
            }

            tokio::select! {
                maybe_message = outgoing_rx.recv(), if pending_outbound.is_none() && !force_incoming && !pong_deadline_expired => {
                    let Some(message) = maybe_message else {
                        break TransportExitReason::OutgoingClosed;
                    };
                    messages_dequeued += 1;
                    if let codex_exec_server_protocol::JSONRPCMessage::Request(request) = &message {
                        // Link transport progress to the existing RPC trace without copying
                        // its method, ID, payload or unvalidated trace carrier into fields.
                        let span = tracing::info_span!("codex.exec_server.noise_request_write", stream_id);
                        if let Some(trace) = &request.trace {
                            codex_otel::set_parent_from_w3c_trace_context(&span, trace);
                        }
                        // Live JSON correlation reads OtelData before this span closes.
                        // Setting a remote parent alone leaves its trace ID lazy.
                        let _ = codex_otel::span_w3c_trace_context(&span);
                        tracing::event!(
                            name: "codex.exec_server.request_dequeued",
                            target: "codex_otel.trace_safe",
                            parent: &span,
                            tracing::Level::INFO,
                            event.name = "codex.exec_server.request_dequeued",
                            stream_id,
                            message_sequence = messages_dequeued,
                            outgoing_queue_depth = outgoing_rx.len(),
                        );
                        pending_request = Some((span, Instant::now()));
                    }
                    let framed = match frame_jsonrpc_message(&message) {
                        Ok(framed) => framed,
                        Err(error) => {
                            warn!("failed to frame JSON-RPC payload for Noise relay: {error}");
                            break TransportExitReason::Framing;
                        }
                    };
                    let request_trace = match message {
                        codex_exec_server_protocol::JSONRPCMessage::Request(request) => request.trace,
                        codex_exec_server_protocol::JSONRPCMessage::Notification(_)
                        | codex_exec_server_protocol::JSONRPCMessage::Response(_)
                        | codex_exec_server_protocol::JSONRPCMessage::Error(_) => None,
                    };
                    pending_outbound = Some((framed, 0, request_trace));
                }
                _ = std::future::ready(()), if pending_outbound.is_some() && !force_incoming && !pong_deadline_expired => {
                    let seq = match take_next_sequence(&mut next_outbound_seq) {
                        Ok(seq) => seq,
                        Err(error) => {
                            warn!("Noise relay sequence exhausted: {error}");
                            break 'relay TransportExitReason::SequenceExhausted;
                        }
                    };
                    let (ciphertext, next_offset, message_complete, request_trace) = {
                        let Some((framed, offset, request_trace)) = pending_outbound.as_mut() else {
                            continue;
                        };
                        let next_offset = (*offset + NOISE_RECORD_PLAINTEXT_LEN).min(framed.len());
                        let ciphertext = match transport.encrypt(&framed[*offset..next_offset]) {
                            Ok(ciphertext) => ciphertext,
                            Err(error) => {
                                warn!("failed to encrypt JSON-RPC payload for Noise relay: {error}");
                                break 'relay TransportExitReason::Encryption;
                            }
                        };
                        (
                            ciphertext,
                            next_offset,
                            next_offset == framed.len(),
                            request_trace.take(),
                        )
                    };
                    let frame =
                        RelayMessageFrame::data(stream_id.clone(), seq, ciphertext, request_trace);
                    // A Pong can arrive after the readiness check while this write owns the
                    // combined sink and stream. A single bounded record can therefore hit the
                    // deadline and disconnect with that Pong queued. Treat that as write
                    // backpressure; this loop yields only between records.
                    write_started_at = Some(Instant::now());
                    write_kind = "data";
                    if let Err(error) = send_websocket_message(
                        &mut websocket,
                        Message::Binary(encode_relay_message_frame(&frame).into()),
                        pong_watchdog.write_deadline(tokio::time::Instant::now()),
                    )
                    .await
                    {
                        warn!("failed to write Noise relay websocket: {error}");
                        break 'relay error.exit_reason();
                    }
                    last_write_at = Instant::now();
                    write_started_at = None;
                    records_written += 1;
                    if message_complete {
                        messages_written += 1;
                        if let Some((span, started_at)) = pending_request.take() {
                            tracing::event!(
                                name: "codex.exec_server.request_written",
                                target: "codex_otel.trace_safe",
                                parent: &span,
                                tracing::Level::INFO,
                                event.name = "codex.exec_server.request_written",
                                stream_id,
                                message_sequence = messages_dequeued,
                                write_elapsed_ms = started_at.elapsed().as_millis() as u64,
                            );
                        }
                        pending_outbound = None;
                    } else if let Some((_framed, offset, _request_trace)) = pending_outbound.as_mut() {
                        *offset = next_offset;
                    }
                }
                _ = &mut pong_deadline, if pong_watchdog.deadline().is_some() && !force_incoming => {
                    continue;
                }
                _ = keepalive.tick(), if pong_watchdog.deadline().is_none() => {
                    write_started_at = Some(Instant::now());
                    write_kind = "keepalive";
                    if let Err(error) = send_keepalive_ping(
                        &mut websocket,
                        &mut pong_watchdog,
                        pong_deadline.as_mut(),
                    )
                    .await
                    {
                        warn!("failed to write Noise relay keepalive ping: {error}");
                        break error.exit_reason();
                    }
                    last_write_at = Instant::now();
                    write_started_at = None;
                    heartbeat.record(diagnostics::HeartbeatProgress::PingWritten, &stream_id);
                    frames_drained_after_pong_deadline = 0;
                }
                incoming_message = websocket.next() => {
                    force_incoming = false;
                    let Some(incoming_message) = incoming_message else {
                        break TransportExitReason::WebsocketEnded;
                    };
                    if incoming_message.is_ok() {
                        last_read_at = Instant::now();
                        frames_read += 1;
                    }
                    // Count each completed read after expiry. If only the deadline arm
                    // advanced this counter, reads won by a simultaneously ready incoming
                    // arm would not count toward the 32-frame cap.
                    if pong_watchdog
                        .deadline()
                        .is_some_and(|deadline| tokio::time::Instant::now() >= deadline)
                    {
                        frames_drained_after_pong_deadline += 1;
                    }
                    match incoming_message {
                        Ok(Message::Binary(payload)) => {
                            let frame = match decode_relay_message_frame(payload.as_ref()) {
                                Ok(frame) => frame,
                                Err(error) => {
                                    send_malformed(&incoming_tx, error.to_string());
                                    break TransportExitReason::InvalidFrame;
                                }
                            };
                            if frame.stream_id != stream_id {
                                continue;
                            }
                            match frame.validate() {
                                Ok(RelayFrameBodyKind::Data) => {
                                    let data = match frame.into_data() {
                                        Ok(data) => data,
                                        Err(error) => {
                                            send_malformed(&incoming_tx, error.to_string());
                                            break TransportExitReason::InvalidFrame;
                                        }
                                    };
                                    if let Err(error) = receive_data(
                                        &mut inbound_ciphertexts,
                                        &mut transport,
                                        &mut inbound_decoder,
                                        data,
                                        pong_watchdog.write_deadline(tokio::time::Instant::now()),
                                        &incoming_tx,
                                    )
                                    .await
                                    {
                                        if matches!(error, ExecServerError::Closed) {
                                            break TransportExitReason::ApplicationDelivery;
                                        }
                                        send_malformed(&incoming_tx, error.to_string());
                                        break TransportExitReason::InvalidData;
                                    }
                                }
                                Ok(RelayFrameBodyKind::Reset) => {
                                    let _ = incoming_tx.try_send(
                                        JsonRpcConnectionEvent::Disconnected {
                                            reason: Some(
                                                NOISE_RELAY_RESET_DISCONNECT_REASON.to_string(),
                                            ),
                                        },
                                    );
                                    break TransportExitReason::RelayReset;
                                }
                                Ok(
                                    RelayFrameBodyKind::Ack
                                    | RelayFrameBodyKind::Resume
                                    | RelayFrameBodyKind::Heartbeat,
                                ) => {}
                                Ok(RelayFrameBodyKind::Handshake) | Err(_) => {
                                    send_malformed(
                                        &incoming_tx,
                                        "Noise relay received invalid post-handshake frame".to_string(),
                                    );
                                    break TransportExitReason::InvalidFrame;
                                }
                            }
                        }
                        Ok(Message::Close(_)) => break TransportExitReason::WebsocketClose,
                        Ok(Message::Pong(_)) => {
                            heartbeat.record(diagnostics::HeartbeatProgress::PongReceived, &stream_id);
                            pong_watchdog.received_pong();
                            frames_drained_after_pong_deadline = 0;
                        }
                        Ok(Message::Ping(_) | Message::Frame(_)) => {}
                        Ok(Message::Text(_)) => {
                            send_malformed(
                                &incoming_tx,
                                "Noise relay transport expects binary protobuf frames".to_string(),
                            );
                            break TransportExitReason::UnexpectedText;
                        }
                        Err(error) => {
                            debug!("Noise relay websocket read failed: {error}");
                            read_reason = websocket_read_error_reason(&error);
                            break TransportExitReason::WebsocketRead;
                        }
                    }
                }
            }
        };
        // Fixed reasons and local counters only. Raw errors, frames and peer-provided
        // close/reset text must remain outside the trace-safe target.
        tracing::event!(
            name: "codex.exec_server.noise_transport_closed",
            target: "codex_otel.trace_safe",
            tracing::Level::INFO,
            event.name = "codex.exec_server.noise_transport_closed",
            noise_side = "harness",
            noise_reason = exit_reason.as_str(),
            read_reason,
            stream_id,
            messages_dequeued,
            messages_written,
            pings_written = heartbeat.pings_written,
            pongs_received = heartbeat.pongs_received,
            connection_age_ms = connected_at.elapsed().as_millis() as u64,
            last_read_age_ms = last_read_at.elapsed().as_millis() as u64,
            last_write_age_ms = last_write_at.elapsed().as_millis() as u64,
            write_pending = write_started_at.is_some(),
            write_kind = if write_started_at.is_some() { write_kind } else { "none" },
            write_wait_ms = write_started_at.map(|at| at.elapsed().as_millis() as u64).unwrap_or(0),
            pong_pending = pong_watchdog.deadline().is_some(),
            pong_deadline_overdue_ms = pong_watchdog.deadline()
                .map(|at| Instant::now().saturating_duration_since(at).as_millis() as u64).unwrap_or(0),
            frames_read,
            records_written,
            outgoing_queue_depth = outgoing_rx.len(),
            incoming_queue_depth = incoming_tx.max_capacity() - incoming_tx.capacity(),
        );
        let _ = disconnected_tx.send(true);
    }
    .instrument(stream_span));

    NoiseHarnessConnection {
        connection: JsonRpcConnection {
            outgoing_tx,
            incoming_rx,
            disconnected_rx,
            task_handles: vec![websocket_task],
            transport: JsonRpcTransport::Plain,
        },
        handshake_ready: handshake_ready_rx,
        stream_id: connection_stream_id,
        handshake_started,
    }
}

// Classify locally typed errors only; their text can contain untrusted wire data.
fn websocket_read_error_reason(error: &WebSocketError) -> &'static str {
    match error {
        WebSocketError::Io(error) => match error.kind() {
            std::io::ErrorKind::ConnectionReset => "websocket_read_connection_reset",
            std::io::ErrorKind::ConnectionAborted => "websocket_read_connection_aborted",
            std::io::ErrorKind::UnexpectedEof => "websocket_read_unexpected_eof",
            std::io::ErrorKind::TimedOut => "websocket_read_timed_out",
            _ => "websocket_read_io_other",
        },
        WebSocketError::Protocol(ProtocolError::ResetWithoutClosingHandshake) => {
            "websocket_read_reset_without_close"
        }
        WebSocketError::Protocol(_) => "websocket_read_protocol",
        WebSocketError::ConnectionClosed | WebSocketError::AlreadyClosed => "websocket_read_closed",
        WebSocketError::Tls(_) => "websocket_read_tls",
        _ => "websocket_read_other",
    }
}

async fn send_websocket_message<T, E>(
    websocket: &mut T,
    message: Message,
    deadline: tokio::time::Instant,
) -> Result<(), WebsocketWriteError>
where
    T: Sink<Message, Error = E> + Unpin,
    E: std::fmt::Display,
{
    match tokio::time::timeout_at(deadline, websocket.send(message)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(WebsocketWriteError::Transport(error.to_string())),
        Err(_) => Err(WebsocketWriteError::Timeout),
    }
}

async fn send_keepalive_ping<T, E>(
    websocket: &mut T,
    pong_watchdog: &mut WebSocketPongWatchdog,
    pong_deadline: std::pin::Pin<&mut tokio::time::Sleep>,
) -> Result<(), WebsocketWriteError>
where
    T: Sink<Message, Error = E> + Unpin,
    E: std::fmt::Display,
{
    send_websocket_message(
        websocket,
        Message::Ping(Vec::new().into()),
        pong_watchdog.write_deadline(tokio::time::Instant::now()),
    )
    .await?;
    // Start the response clock after the Ping flushes; waiting for sink capacity
    // is governed by the write deadline above.
    pong_watchdog.ping_sent(tokio::time::Instant::now());
    if let Some(deadline) = pong_watchdog.deadline() {
        pong_deadline.reset(deadline);
    }
    Ok(())
}

/// Order and decrypt one relay frame, then emit any complete JSON-RPC messages.
/// Relay records and JSON-RPC messages do not share boundaries, so reassembly
/// happens after decryption.
async fn receive_data(
    inbound_ciphertexts: &mut OrderedCiphertextFrames,
    transport: &mut NoiseTransport,
    decoder: &mut ClientJsonRpcMessageDecoder,
    data: RelayData,
    delivery_deadline: tokio::time::Instant,
    incoming_tx: &mpsc::Sender<JsonRpcConnectionEvent>,
) -> Result<(), ExecServerError> {
    // Ordering must happen before decryption because Noise transport nonces are
    // implicit. A future or duplicate ciphertext passed directly to Clatter
    // would desynchronize the channel.
    for ciphertext in inbound_ciphertexts.push(data.seq, data.payload)? {
        let plaintext = transport.decrypt(&ciphertext).map_err(|error| {
            ExecServerError::Protocol(format!("Noise relay decryption failed: {error}"))
        })?;

        // The authenticated byte stream can carry partial or multiple JSON-RPC
        // messages; emit only complete, successfully parsed messages.
        for message in decoder.push(&plaintext)? {
            send_incoming_event(
                incoming_tx,
                JsonRpcConnectionEvent::message(message),
                delivery_deadline,
            )
            .await?;
        }
    }
    Ok(())
}

async fn send_incoming_event(
    incoming_tx: &mpsc::Sender<JsonRpcConnectionEvent>,
    event: JsonRpcConnectionEvent,
    deadline: tokio::time::Instant,
) -> Result<(), ExecServerError> {
    let delivery_started = Instant::now();
    match tokio::time::timeout_at(deadline, incoming_tx.send(event)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(_)) => Err(ExecServerError::Closed),
        Err(_) => {
            tracing::event!(
                name: "codex.exec_server.noise_application_backpressure",
                target: "codex_otel.trace_safe",
                tracing::Level::WARN,
                event.name = "codex.exec_server.noise_application_backpressure",
                noise_side = "harness",
                noise_reason = "application_backpressure",
                delivery_wait_ms = delivery_started.elapsed().as_millis() as u64,
                incoming_queue_depth = incoming_tx.max_capacity() - incoming_tx.capacity(),
                incoming_queue_capacity = incoming_tx.max_capacity(),
            );
            Err(ExecServerError::Closed)
        }
    }
}

fn send_malformed(incoming_tx: &mpsc::Sender<JsonRpcConnectionEvent>, reason: String) {
    let _ = incoming_tx.try_send(JsonRpcConnectionEvent::MalformedMessage { reason });
}

fn send_disconnected(
    incoming_tx: &mpsc::Sender<JsonRpcConnectionEvent>,
    disconnected_tx: &watch::Sender<bool>,
    reason: String,
) {
    let _ = disconnected_tx.send(true);
    let _ = incoming_tx.try_send(JsonRpcConnectionEvent::Disconnected {
        reason: Some(reason),
    });
}

#[cfg(test)]
#[path = "harness_tests.rs"]
mod tests;
