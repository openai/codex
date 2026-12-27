use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::Result;
use codex_exec_server_protocol::JSONRPCMessage;
use codex_exec_server_protocol::JSONRPCResponse;
use codex_exec_server_protocol::RequestId;
use futures::SinkExt;
use futures::StreamExt;
use opentelemetry::trace::SpanId;
use opentelemetry::trace::TracerProvider as _;
use opentelemetry_sdk::trace::InMemorySpanExporter;
use opentelemetry_sdk::trace::SdkTracerProvider;
use pretty_assertions::assert_eq;
use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio::time::timeout;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::accept_async;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;
use tokio_util::task::AbortOnDropHandle;
use tracing::instrument::WithSubscriber;
use tracing_subscriber::Layer;
use tracing_subscriber::filter::filter_fn;
use tracing_subscriber::layer::SubscriberExt;
use uuid::Uuid;

use super::HARNESS_KEY_VALIDATION_TIMEOUT;
use super::HarnessKeyValidator;
use super::MAX_ACTIVE_NOISE_RELAY_STREAMS;
use super::MAX_FAILED_NOISE_HANDSHAKES;
use super::MAX_HARNESS_KEY_AUTHORIZATION_BYTES;
use super::NOISE_HANDSHAKE_FAILURE_COOLDOWN;
use super::RendezvousDisconnectReason;
use super::run_multiplexed_environment;
use crate::ExecServerClient;
use crate::ExecServerClientConnectOptions;
use crate::ExecServerError;
use crate::ExecServerRuntimeOptions;
use crate::connection::JsonRpcConnection;
use crate::connection::JsonRpcConnectionEvent;
use crate::noise_channel::InitiatorHandshake;
use crate::noise_channel::NoiseChannelIdentity;
use crate::noise_channel::NoiseChannelPublicKey;
use crate::noise_channel::noise_channel_prologue;
use crate::noise_relay::NoiseHarnessConnectionArgs;
use crate::noise_relay::admission::InboundAdmission;
use crate::noise_relay::message_framing::JsonRpcMessageDecoder;
use crate::noise_relay::message_framing::frame_jsonrpc_message;
use crate::noise_relay::noise_harness_connection_from_websocket_with_readiness;
use crate::noise_relay::stream_handler::NoiseOutboundMessage;
use crate::noise_relay::stream_handler::NoiseStreamConnection;
use crate::noise_relay::stream_handler::NoiseStreamHandler;
use crate::relay::RelayFrameBodyKind;
use crate::relay::decode_relay_message_frame;
use crate::relay::encode_relay_message_frame;
use crate::relay_proto::RelayMessageFrame;
use crate::rpc::SESSION_ALREADY_ATTACHED_ERROR_CODE;
use crate::server::ConnectionProcessor;

const ENVIRONMENT_ID: &str = "environment-1";
const EXECUTOR_REGISTRATION_ID: &str = "registration-1";

async fn next_relay_frame<S>(websocket: &mut WebSocketStream<S>) -> Result<RelayMessageFrame>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    loop {
        match websocket.next().await {
            Some(Ok(Message::Binary(payload))) => {
                return Ok(decode_relay_message_frame(payload.as_ref())?);
            }
            Some(Ok(Message::Ping(payload))) => websocket.send(Message::Pong(payload)).await?,
            Some(Ok(Message::Pong(_) | Message::Frame(_))) => {}
            Some(Ok(message)) => anyhow::bail!("expected relay frame, got {message:?}"),
            Some(Err(error)) => return Err(error.into()),
            None => anyhow::bail!("environment closed before sending relay frame"),
        }
    }
}

#[derive(Clone)]
struct EchoMessages;

impl NoiseStreamHandler for EchoMessages {
    type Incoming = JSONRPCMessage;
    type Outgoing = JSONRPCMessage;

    fn decode(payload: bytes::Bytes) -> Result<Self::Incoming, ExecServerError> {
        Ok(serde_json::from_slice(&payload)?)
    }

    fn encode(message: Self::Outgoing) -> Result<NoiseOutboundMessage, ExecServerError> {
        NoiseOutboundMessage::json_rpc(message)
    }

    async fn run_connection(
        self,
        mut connection: NoiseStreamConnection<Self::Incoming, Self::Outgoing>,
    ) {
        while let Some(message) = connection.incoming_rx.recv().await {
            if connection.outgoing_tx.send(message).await.is_err() {
                break;
            }
        }
    }
}

#[derive(Clone)]
struct ObservedRegistration(
    ConnectionProcessor,
    tokio::sync::mpsc::Sender<Option<(String, String)>>,
);

impl NoiseStreamHandler for ObservedRegistration {
    type Incoming = JsonRpcConnectionEvent;
    type Outgoing = <ConnectionProcessor as NoiseStreamHandler>::Outgoing;

    fn decode(payload: bytes::Bytes) -> Result<Self::Incoming, ExecServerError> {
        ConnectionProcessor::decode(payload)
    }
    fn encode(message: Self::Outgoing) -> Result<NoiseOutboundMessage, ExecServerError> {
        ConnectionProcessor::encode(message)
    }
    async fn run_connection(
        self,
        connection: NoiseStreamConnection<Self::Incoming, Self::Outgoing>,
    ) {
        let registration = connection
            .executor_registration
            .as_ref()
            .map(|registration| {
                (
                    registration.environment_id.clone(),
                    registration.executor_registration_id.clone(),
                )
            });
        let _ = self.1.send(registration).await;
        NoiseStreamHandler::run_connection(self.0, connection).await;
    }
}

#[tokio::test]
async fn missing_pong_disconnects_physical_relay() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let websocket_url = format!("ws://{}", listener.local_addr()?);
    let harness_connection = tokio::spawn(connect_async(websocket_url));
    let (socket, _peer_addr) = listener.accept().await?;
    let environment_websocket = accept_async(socket).await?;
    let (_harness_websocket, _response) = harness_connection.await??;

    let environment_task = tokio::spawn(run_multiplexed_environment(
        environment_websocket,
        ConnectionProcessor::new(ExecServerRuntimeOptions::new(
            std::env::current_exe()?,
            /*codex_linux_sandbox_exe*/ None,
        )?),
        ENVIRONMENT_ID.to_string(),
        EXECUTOR_REGISTRATION_ID.to_string(),
        NoiseChannelIdentity::generate()?,
        BlockingValidator {
            calls: Arc::new(AtomicUsize::new(0)),
            release: Arc::new(Notify::new()),
        },
        /*admission*/ None,
    ));

    assert_eq!(
        timeout(Duration::from_secs(1), environment_task).await??,
        RendezvousDisconnectReason::PongTimeout
    );
    Ok(())
}

#[tokio::test]
async fn pong_keeps_physical_relay_connected() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let websocket_url = format!("ws://{}", listener.local_addr()?);
    let harness_connection = tokio::spawn(connect_async(websocket_url));
    let (socket, _peer_addr) = listener.accept().await?;
    let environment_websocket = accept_async(socket).await?;
    let (mut harness_websocket, _response) = harness_connection.await??;

    let environment_task = tokio::spawn(run_multiplexed_environment(
        environment_websocket,
        ConnectionProcessor::new(ExecServerRuntimeOptions::new(
            std::env::current_exe()?,
            /*codex_linux_sandbox_exe*/ None,
        )?),
        ENVIRONMENT_ID.to_string(),
        EXECUTOR_REGISTRATION_ID.to_string(),
        NoiseChannelIdentity::generate()?,
        BlockingValidator {
            calls: Arc::new(AtomicUsize::new(0)),
            release: Arc::new(Notify::new()),
        },
        /*admission*/ None,
    ));

    timeout(Duration::from_secs(1), async {
        let mut pings = 0;
        while pings < 6 {
            match harness_websocket.next().await {
                Some(Ok(Message::Ping(payload))) => {
                    harness_websocket.send(Message::Pong(payload)).await?;
                    pings += 1;
                }
                Some(Ok(Message::Pong(_) | Message::Frame(_))) => {}
                Some(Ok(message)) => anyhow::bail!("expected keepalive ping, got {message:?}"),
                Some(Err(error)) => return Err(error.into()),
                None => anyhow::bail!("environment disconnected before six keepalive pings"),
            }
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    harness_websocket.close(None).await?;
    assert_eq!(
        timeout(Duration::from_secs(1), environment_task).await??,
        RendezvousDisconnectReason::PeerClose
    );
    Ok(())
}

#[derive(Clone)]
struct BlockingValidator {
    calls: Arc<AtomicUsize>,
    release: Arc<Notify>,
}

impl HarnessKeyValidator for BlockingValidator {
    fn validate_harness_key(
        &self,
        _harness_public_key: &NoiseChannelPublicKey,
        _authorization: &str,
        _stream_id: Option<Uuid>,
    ) -> impl std::future::Future<Output = Result<(), ExecServerError>> + Send {
        let calls = Arc::clone(&self.calls);
        let release = Arc::clone(&self.release);
        async move {
            calls.fetch_add(1, Ordering::SeqCst);
            release.notified().await;
            Ok(())
        }
    }
}

#[derive(Clone)]
struct DiagnosticValidator {
    blocking: BlockingValidator,
    timeout_started: Arc<Notify>,
}

impl HarnessKeyValidator for DiagnosticValidator {
    async fn validate_harness_key(
        &self,
        harness_public_key: &NoiseChannelPublicKey,
        authorization: &str,
        stream_id: Option<Uuid>,
    ) -> Result<(), ExecServerError> {
        match authorization {
            "reset-authorization-secret" | "timeout-authorization-secret" => {
                assert!(stream_id.is_some());
                self.timeout_started.notify_one();
                std::future::pending().await
            }
            "http-authorization-secret" => Err(ExecServerError::EnvironmentRegistryHttp {
                status: http::StatusCode::SERVICE_UNAVAILABLE,
                code: None,
                message: "registry-response-secret".to_string(),
            }),
            _ => {
                // The existing healthy streams use non-UUID identifiers.
                assert_eq!(stream_id, None);
                self.blocking
                    .validate_harness_key(harness_public_key, authorization, stream_id)
                    .await
            }
        }
    }
}

#[tokio::test]
async fn processor_exit_resets_noise_harness_stream() -> Result<()> {
    let (registration_tx, mut registration_rx) = tokio::sync::mpsc::channel(1);
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let connecting = tokio::spawn(connect_async(format!("ws://{}", listener.local_addr()?)));
    let (socket, _) = listener.accept().await?;
    let environment_websocket = accept_async(socket).await?;
    let (harness_websocket, _) = connecting.await??;
    let identity = NoiseChannelIdentity::generate()?;
    let release = Arc::new(Notify::new());
    release.notify_one();
    let environment_task = AbortOnDropHandle::new(tokio::spawn(run_multiplexed_environment(
        environment_websocket,
        ObservedRegistration(
            ConnectionProcessor::new(ExecServerRuntimeOptions::new(
                std::env::current_exe()?,
                /*codex_linux_sandbox_exe*/ None,
            )?),
            registration_tx,
        ),
        ENVIRONMENT_ID.to_string(),
        EXECUTOR_REGISTRATION_ID.to_string(),
        identity.clone(),
        BlockingValidator {
            calls: Arc::new(AtomicUsize::new(0)),
            release,
        },
        /*admission*/ None,
    )));
    let mut connection = noise_harness_connection_from_websocket_with_readiness(
        harness_websocket,
        NoiseHarnessConnectionArgs {
            connection_label: "processor exit test".to_string(),
            environment_id: ENVIRONMENT_ID.to_string(),
            executor_registration_id: EXECUTOR_REGISTRATION_ID.to_string(),
            identity: NoiseChannelIdentity::generate()?,
            responder_public_key: identity.public_key(),
            harness_key_authorization: "authorization".to_string(),
        },
    )
    .connection;
    // Valid JSON reaches the processor; an unsolicited response closes it and
    // aborts its writer. The physical relay must still deliver the reset.
    connection
        .outgoing_tx
        .send(JSONRPCMessage::Response(JSONRPCResponse {
            id: RequestId::Integer(1),
            result: serde_json::Value::Null,
        }))
        .await?;
    assert_eq!(
        timeout(Duration::from_secs(1), registration_rx.recv()).await?,
        Some(Some((
            ENVIRONMENT_ID.to_string(),
            EXECUTOR_REGISTRATION_ID.to_string()
        ))),
    );
    assert!(matches!(
        timeout(Duration::from_secs(1), connection.incoming_rx.recv()).await?,
        Some(JsonRpcConnectionEvent::Disconnected { reason: Some(reason) })
            if reason == "Noise relay stream reset"
    ));
    for task in connection.task_handles {
        task.abort();
        let _ = task.await;
    }
    environment_task.abort();
    let _ = environment_task.await;
    Ok(())
}

#[tokio::test]
async fn direct_noise_reconnect_replaces_only_the_same_harness() -> Result<()> {
    let processor = ConnectionProcessor::new(ExecServerRuntimeOptions::new(
        std::env::current_exe()?,
        /*codex_linux_sandbox_exe*/ None,
    )?);
    let executor = NoiseChannelIdentity::generate()?;
    let harness = NoiseChannelIdentity::generate()?;
    let options = ExecServerClientConnectOptions {
        initialize_timeout: Duration::from_secs(1),
        ..ExecServerClientConnectOptions::default()
    };

    // The replacement opens first but initializes last.
    let (replacement, _replacement_relay) =
        open_inbound_noise_test_connection(&processor, &executor, harness.clone()).await?;
    let (original, original_relay) =
        open_inbound_noise_test_connection(&processor, &executor, harness).await?;
    let mut original_disconnected = original.disconnected_rx.clone();
    let original = ExecServerClient::connect(original, options.clone()).await?;
    let session_id = original
        .session_id()
        .expect("initialize should return a session");
    let resume = ExecServerClientConnectOptions {
        resume_session_id: Some(session_id.clone()),
        ..options
    };

    let (mismatched, _mismatched_relay) = open_inbound_noise_test_connection(
        &processor,
        &executor,
        NoiseChannelIdentity::generate()?,
    )
    .await?;
    assert!(matches!(
        ExecServerClient::connect(mismatched, resume.clone()).await,
        Err(ExecServerError::Server {
            code: SESSION_ALREADY_ATTACHED_ERROR_CODE,
            ..
        })
    ));
    original.force_environment_info().await?;

    let replacement = ExecServerClient::connect(replacement, resume).await?;
    assert_eq!(replacement.session_id(), Some(session_id));
    let _ = timeout(
        Duration::from_secs(1),
        original_disconnected.wait_for(|disconnected| *disconnected),
    )
    .await??;
    timeout(Duration::from_secs(1), original_relay).await??;
    replacement.force_environment_info().await?;
    Ok(())
}

async fn open_inbound_noise_test_connection(
    processor: &ConnectionProcessor,
    executor: &NoiseChannelIdentity,
    harness: NoiseChannelIdentity,
) -> Result<(
    JsonRpcConnection,
    AbortOnDropHandle<RendezvousDisconnectReason>,
)> {
    let (client, server) = tokio::io::duplex(64 * 1024);
    let ((harness_websocket, _), executor_websocket) = tokio::try_join!(
        tokio_tungstenite::client_async("ws://localhost", client),
        accept_async(server),
    )?;
    let release = Arc::new(Notify::new());
    release.notify_one();
    let relay = AbortOnDropHandle::new(tokio::spawn(run_multiplexed_environment(
        executor_websocket,
        processor.clone(),
        ENVIRONMENT_ID.to_string(),
        EXECUTOR_REGISTRATION_ID.to_string(),
        executor.clone(),
        BlockingValidator {
            calls: Arc::new(AtomicUsize::new(0)),
            release,
        },
        Some(InboundAdmission {
            budget: Arc::default(),
            authorized: Arc::default(),
            shutdown: Default::default(),
        }),
    )));
    let connection = noise_harness_connection_from_websocket_with_readiness(
        harness_websocket,
        NoiseHarnessConnectionArgs {
            connection_label: "direct Noise test".to_string(),
            environment_id: ENVIRONMENT_ID.to_string(),
            executor_registration_id: EXECUTOR_REGISTRATION_ID.to_string(),
            identity: harness,
            responder_public_key: executor.public_key(),
            harness_key_authorization: "authorization".to_string(),
        },
    );
    timeout(Duration::from_secs(1), connection.handshake_ready).await???;
    Ok((connection.connection, relay))
}

#[tokio::test]
async fn pending_harness_key_validation_does_not_block_new_handshakes() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let websocket_url = format!("ws://{}", listener.local_addr()?);
    let harness_connection = tokio::spawn(connect_async(websocket_url));
    let (socket, _peer_addr) = listener.accept().await?;
    let environment_websocket = accept_async(socket).await?;
    let (mut harness_websocket, _response) = harness_connection.await??;

    let environment_identity = NoiseChannelIdentity::generate()?;
    let harness_identity = NoiseChannelIdentity::generate()?;
    let calls = Arc::new(AtomicUsize::new(0));
    let environment_task = tokio::spawn(run_multiplexed_environment(
        environment_websocket,
        ConnectionProcessor::new(ExecServerRuntimeOptions::new(
            std::env::current_exe()?,
            /*codex_linux_sandbox_exe*/ None,
        )?),
        ENVIRONMENT_ID.to_string(),
        EXECUTOR_REGISTRATION_ID.to_string(),
        environment_identity.clone(),
        BlockingValidator {
            calls: Arc::clone(&calls),
            release: Arc::new(Notify::new()),
        },
        /*admission*/ None,
    ));

    for stream_id in ["stream-1", "stream-2"] {
        let prologue = noise_channel_prologue(ENVIRONMENT_ID, EXECUTOR_REGISTRATION_ID, stream_id);
        let (_handshake, request) = InitiatorHandshake::start(
            &harness_identity,
            &environment_identity.public_key(),
            &prologue,
            b"authorization",
        )?;
        let frame = RelayMessageFrame::handshake(stream_id.to_string(), request);
        harness_websocket
            .send(Message::Binary(encode_relay_message_frame(&frame).into()))
            .await?;
    }

    timeout(Duration::from_secs(1), async {
        while calls.load(Ordering::SeqCst) != 2 {
            tokio::task::yield_now().await;
        }
    })
    .await?;

    harness_websocket.close(None).await?;
    timeout(Duration::from_secs(1), environment_task).await??;
    Ok(())
}

#[tokio::test]
async fn duplicate_handshakes_pause_admission_without_disconnecting() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let websocket_url = format!("ws://{}", listener.local_addr()?);
    let harness_connection = tokio::spawn(connect_async(websocket_url));
    let (socket, _peer_addr) = listener.accept().await?;
    let environment_websocket = accept_async(socket).await?;
    let (mut harness_websocket, _response) = harness_connection.await??;

    let environment_identity = NoiseChannelIdentity::generate()?;
    let harness_identity = NoiseChannelIdentity::generate()?;
    let calls = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(Notify::new());
    let environment_task = tokio::spawn(run_multiplexed_environment(
        environment_websocket,
        ConnectionProcessor::new(ExecServerRuntimeOptions::new(
            std::env::current_exe()?,
            /*codex_linux_sandbox_exe*/ None,
        )?),
        ENVIRONMENT_ID.to_string(),
        EXECUTOR_REGISTRATION_ID.to_string(),
        environment_identity.clone(),
        BlockingValidator {
            calls: Arc::clone(&calls),
            release: Arc::clone(&release),
        },
        /*admission*/ None,
    ));

    let stream_id = "stream-1";
    let prologue = noise_channel_prologue(ENVIRONMENT_ID, EXECUTOR_REGISTRATION_ID, stream_id);
    let (_handshake, request) = InitiatorHandshake::start(
        &harness_identity,
        &environment_identity.public_key(),
        &prologue,
        b"authorization",
    )?;
    let frame = RelayMessageFrame::handshake(stream_id.to_string(), request);
    let encoded = encode_relay_message_frame(&frame);
    harness_websocket
        .send(Message::Binary(encoded.clone().into()))
        .await?;
    timeout(Duration::from_secs(1), async {
        while calls.load(Ordering::SeqCst) != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await?;

    for attempt in 1..MAX_FAILED_NOISE_HANDSHAKES {
        if attempt > 1 {
            harness_websocket
                .send(Message::Binary(encoded.clone().into()))
                .await?;
            timeout(Duration::from_secs(1), async {
                while calls.load(Ordering::SeqCst) != attempt {
                    tokio::task::yield_now().await;
                }
            })
            .await?;
        }
        harness_websocket
            .send(Message::Binary(encoded.clone().into()))
            .await?;
        let reset = timeout(
            Duration::from_secs(1),
            next_relay_frame(&mut harness_websocket),
        )
        .await??;
        assert_eq!(reset.stream_id, stream_id);
        assert_eq!(reset.validate()?, RelayFrameBodyKind::Reset);
    }

    harness_websocket
        .send(Message::Binary(encoded.clone().into()))
        .await?;
    timeout(Duration::from_secs(1), async {
        while calls.load(Ordering::SeqCst) != MAX_FAILED_NOISE_HANDSHAKES {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    harness_websocket
        .send(Message::Binary(encoded.clone().into()))
        .await?;
    let reset = timeout(
        Duration::from_secs(1),
        next_relay_frame(&mut harness_websocket),
    )
    .await??;
    assert_eq!(reset.validate()?, RelayFrameBodyKind::Reset);
    // The next valid request is rejected before starting another registry check.
    harness_websocket
        .send(Message::Binary(encoded.into()))
        .await?;
    let reset = timeout(
        Duration::from_secs(1),
        next_relay_frame(&mut harness_websocket),
    )
    .await??;
    assert_eq!(reset.validate()?, RelayFrameBodyKind::Reset);
    assert_eq!(calls.load(Ordering::SeqCst), MAX_FAILED_NOISE_HANDSHAKES);
    harness_websocket.close(None).await?;
    assert_eq!(
        timeout(Duration::from_secs(1), environment_task).await??,
        RendezvousDisconnectReason::PeerClose,
    );
    release.notify_waiters();
    Ok(())
}

#[tokio::test]
async fn oversized_harness_authorization_is_rejected_before_validation() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let websocket_url = format!("ws://{}", listener.local_addr()?);
    let harness_connection = tokio::spawn(connect_async(websocket_url));
    let (socket, _peer_addr) = listener.accept().await?;
    let environment_websocket = accept_async(socket).await?;
    let (mut harness_websocket, _response) = harness_connection.await??;

    let environment_identity = NoiseChannelIdentity::generate()?;
    let harness_identity = NoiseChannelIdentity::generate()?;
    let calls = Arc::new(AtomicUsize::new(0));
    let environment_task = tokio::spawn(run_multiplexed_environment(
        environment_websocket,
        ConnectionProcessor::new(ExecServerRuntimeOptions::new(
            std::env::current_exe()?,
            /*codex_linux_sandbox_exe*/ None,
        )?),
        ENVIRONMENT_ID.to_string(),
        EXECUTOR_REGISTRATION_ID.to_string(),
        environment_identity.clone(),
        BlockingValidator {
            calls: Arc::clone(&calls),
            release: Arc::new(Notify::new()),
        },
        /*admission*/ None,
    ));

    let stream_id = "stream-1";
    let prologue = noise_channel_prologue(ENVIRONMENT_ID, EXECUTOR_REGISTRATION_ID, stream_id);
    let oversized_authorization = vec![b'a'; MAX_HARNESS_KEY_AUTHORIZATION_BYTES + 1];
    let (_handshake, request) = InitiatorHandshake::start(
        &harness_identity,
        &environment_identity.public_key(),
        &prologue,
        &oversized_authorization,
    )?;
    let frame = RelayMessageFrame::handshake(stream_id.to_string(), request);
    harness_websocket
        .send(Message::Binary(encode_relay_message_frame(&frame).into()))
        .await?;

    let Message::Binary(payload) = timeout(Duration::from_secs(1), harness_websocket.next())
        .await?
        .ok_or_else(|| anyhow::anyhow!("environment closed before sending reset"))??
    else {
        anyhow::bail!("expected binary reset frame");
    };
    let reset = decode_relay_message_frame(payload.as_ref())?;
    assert_eq!(reset.validate()?, RelayFrameBodyKind::Reset);
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    harness_websocket.close(None).await?;
    timeout(Duration::from_secs(1), environment_task).await??;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn malformed_handshakes_preserve_active_streams_and_admission_recovers() -> Result<()> {
    // In-memory I/O lets Tokio advance to deadlines only after both peers are idle.
    let (client, server) = tokio::io::duplex(64 * 1024);
    let ((mut harness_websocket, _response), environment_websocket) = tokio::try_join!(
        tokio_tungstenite::client_async("ws://localhost", client),
        accept_async(server),
    )?;

    let environment_identity = NoiseChannelIdentity::generate()?;
    let harness_identity = NoiseChannelIdentity::generate()?;
    let calls = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(Notify::new());
    let timeout_started = Arc::new(Notify::new());
    let mut logs = tempfile::tempfile()?;
    let writer = logs.try_clone()?;
    let span_exporter = InMemorySpanExporter::default();
    let tracer_provider = SdkTracerProvider::builder()
        .with_simple_exporter(span_exporter.clone())
        .build();
    let subscriber = tracing_subscriber::registry()
        .with(
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer(move || writer.try_clone().expect("clone log file"))
                .with_filter(
                    tracing_subscriber::filter::Targets::new().with_default(tracing::Level::WARN),
                ),
        )
        .with(
            tracing_opentelemetry::layer()
                .with_tracer(tracer_provider.tracer("exec-server-noise-test"))
                .with_filter(filter_fn(codex_otel::OtelProvider::trace_export_filter)),
        );
    let environment_task = AbortOnDropHandle::new(tokio::spawn(
        run_multiplexed_environment(
            environment_websocket,
            EchoMessages,
            ENVIRONMENT_ID.to_string(),
            EXECUTOR_REGISTRATION_ID.to_string(),
            environment_identity.clone(),
            DiagnosticValidator {
                blocking: BlockingValidator {
                    calls: Arc::clone(&calls),
                    release: Arc::clone(&release),
                },
                timeout_started: Arc::clone(&timeout_started),
            },
            /*admission*/ None,
        )
        .with_subscriber(subscriber),
    ));

    let healthy_stream_id = "healthy";
    let prologue =
        noise_channel_prologue(ENVIRONMENT_ID, EXECUTOR_REGISTRATION_ID, healthy_stream_id);
    let (handshake, request) = InitiatorHandshake::start(
        &harness_identity,
        &environment_identity.public_key(),
        &prologue,
        b"authorization",
    )?;
    release.notify_one();
    harness_websocket
        .send(Message::Binary(
            encode_relay_message_frame(&RelayMessageFrame::handshake(
                healthy_stream_id.to_string(),
                request,
            ))
            .into(),
        ))
        .await?;
    let response = timeout(
        Duration::from_secs(1),
        next_relay_frame(&mut harness_websocket),
    )
    .await??;
    assert_eq!(response.stream_id, healthy_stream_id);
    let mut healthy_transport = handshake.finish(&response.into_handshake_payload()?)?;

    let valid_stream_id = Uuid::new_v4().to_string();
    for attempt in 0..MAX_FAILED_NOISE_HANDSHAKES {
        let stream_id = if attempt == 0 {
            valid_stream_id.to_uppercase()
        } else {
            format!("malformed-{attempt}")
        };
        let prologue = noise_channel_prologue(ENVIRONMENT_ID, EXECUTOR_REGISTRATION_ID, &stream_id);
        let (_handshake, mut request) = InitiatorHandshake::start(
            &harness_identity,
            &environment_identity.public_key(),
            &prologue,
            b"handshake-authorization-secret",
        )?;
        let last_byte = request.last_mut().expect("handshake request is not empty");
        *last_byte ^= 1;
        let frame = RelayMessageFrame::handshake(stream_id, request);
        harness_websocket
            .send(Message::Binary(encode_relay_message_frame(&frame).into()))
            .await?;
        let reset = timeout(
            Duration::from_secs(1),
            next_relay_frame(&mut harness_websocket),
        )
        .await??;
        assert_eq!(
            reset,
            RelayMessageFrame::reset(
                frame.stream_id,
                crate::noise_relay::NOISE_RELAY_RESET_REASON.to_string(),
            )
        );
    }

    let new_stream_id = "after-cooldown";
    let prologue = noise_channel_prologue(ENVIRONMENT_ID, EXECUTOR_REGISTRATION_ID, new_stream_id);
    let (new_handshake, request) = InitiatorHandshake::start(
        &harness_identity,
        &environment_identity.public_key(),
        &prologue,
        b"authorization",
    )?;
    let new_frame = RelayMessageFrame::handshake(new_stream_id.to_string(), request);
    // Check both immediate rejection and a later attempt that must not extend
    // the cooldown. Encrypted traffic on the healthy stream still round-trips.
    for seq in 0..2 {
        harness_websocket
            .send(Message::Binary(
                encode_relay_message_frame(&new_frame).into(),
            ))
            .await?;
        let reset = timeout(
            Duration::from_secs(1),
            next_relay_frame(&mut harness_websocket),
        )
        .await??;
        assert_eq!(reset.stream_id, new_stream_id);
        assert_eq!(reset.validate()?, RelayFrameBodyKind::Reset);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let message = JSONRPCMessage::Response(JSONRPCResponse {
            id: RequestId::Integer(i64::from(seq)),
            result: serde_json::json!({"healthy": true}),
        });
        let frame = RelayMessageFrame::data(
            healthy_stream_id.to_string(),
            seq,
            healthy_transport.encrypt(&frame_jsonrpc_message(&message)?)?,
            /*trace*/ None,
        );
        harness_websocket
            .send(Message::Binary(encode_relay_message_frame(&frame).into()))
            .await?;
        let response = timeout(
            Duration::from_secs(1),
            next_relay_frame(&mut harness_websocket),
        )
        .await??;
        assert_eq!(response.stream_id, healthy_stream_id);
        let data = response.into_data()?;
        assert_eq!(data.seq, seq);
        let messages =
            JsonRpcMessageDecoder::default().push(&healthy_transport.decrypt(&data.payload)?)?;
        assert_eq!(messages, vec![message]);

        // Service keepalive pings while waiting for the next admission attempt.
        assert!(
            timeout(
                NOISE_HANDSHAKE_FAILURE_COOLDOWN / 2,
                next_relay_frame(&mut harness_websocket),
            )
            .await
            .is_err()
        );
    }

    release.notify_one();
    harness_websocket
        .send(Message::Binary(
            encode_relay_message_frame(&new_frame).into(),
        ))
        .await?;
    let response = timeout(
        Duration::from_secs(1),
        next_relay_frame(&mut harness_websocket),
    )
    .await??;
    assert_eq!(response.stream_id, new_stream_id);
    new_handshake.finish(&response.into_handshake_payload()?)?;
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    // Exercise an incoming reset, an HTTP failure and a validation timeout.
    let reset_stream_id = Uuid::new_v4().to_string();
    for (stream_id, authorization) in [
        (reset_stream_id.clone(), "reset-authorization-secret"),
        (Uuid::new_v4().to_string(), "http-authorization-secret"),
        (Uuid::new_v4().to_string(), "timeout-authorization-secret"),
    ] {
        let prologue = noise_channel_prologue(ENVIRONMENT_ID, EXECUTOR_REGISTRATION_ID, &stream_id);
        let (_handshake, request) = InitiatorHandshake::start(
            &harness_identity,
            &environment_identity.public_key(),
            &prologue,
            authorization.as_bytes(),
        )?;
        let frame = RelayMessageFrame::handshake(stream_id.clone(), request);
        harness_websocket
            .send(Message::Binary(encode_relay_message_frame(&frame).into()))
            .await?;
        if authorization != "http-authorization-secret" {
            timeout_started.notified().await;
        }
        if authorization == "reset-authorization-secret" {
            let frame = RelayMessageFrame::reset(stream_id, "untrusted-reset-secret".to_string());
            harness_websocket
                .send(Message::Binary(encode_relay_message_frame(&frame).into()))
                .await?;
            continue;
        }
        let reset = timeout(
            HARNESS_KEY_VALIDATION_TIMEOUT + Duration::from_secs(1),
            next_relay_frame(&mut harness_websocket),
        )
        .await??;
        assert_eq!(reset.stream_id, stream_id);
        assert_eq!(reset.validate()?, RelayFrameBodyKind::Reset);
    }

    // Diagnostic spans must export without waiting for the relay to close.
    assert!(!environment_task.is_finished());
    let spans = span_exporter.get_finished_spans()?;
    assert!(spans.iter().any(|span| {
        span.name == "codex.exec_server.noise_handshake_diagnostic"
            && span.parent_span_id == SpanId::INVALID
            && [
                ("noise_outcome", "reset_received"),
                ("stream_id", reset_stream_id.as_str()),
            ]
            .iter()
            .all(|(key, value)| {
                span.attributes.iter().any(|attribute| {
                    attribute.key.as_str() == *key && attribute.value.to_string() == *value
                })
            })
    }));

    harness_websocket.close(None).await?;
    assert_eq!(
        timeout(Duration::from_secs(1), environment_task).await??,
        RendezvousDisconnectReason::PeerClose,
    );
    logs.seek(SeekFrom::Start(0))?;
    let mut output = String::new();
    logs.read_to_string(&mut output)?;
    let events: Vec<_> = output
        .lines()
        .filter(|line| line.contains("Noise executor handshake diagnostic"))
        .collect();
    assert_eq!(events.len(), MAX_FAILED_NOISE_HANDSHAKES + 5);
    let rejection = events
        .iter()
        .find(|line| line.contains(&valid_stream_id))
        .expect("correlated rejection");
    for field in [
        "noise_outcome=\"rejected\"",
        "handshake_request",
        ENVIRONMENT_ID,
        EXECUTOR_REGISTRATION_ID,
    ] {
        assert!(rejection.contains(field));
    }
    for (reason, detail) in [
        ("handshake_request", "stream_id=\"invalid\""),
        ("registry_http", "Some(503)"),
        ("validation_timeout", "None"),
        (
            "reset_pending_validation",
            "noise_outcome=\"reset_received\"",
        ),
    ] {
        assert!(
            events
                .iter()
                .any(|line| line.contains(reason) && line.contains(detail))
        );
    }
    assert!(
        events.iter().any(
            |line| line.contains("reset_pending_validation") && line.contains(&reset_stream_id)
        )
    );
    let exported = format!("{spans:?}\n{output}");
    for secret in [
        "malformed-1",
        "after-cooldown",
        "authorization-secret",
        "registry-response-secret",
        "untrusted-reset-secret",
    ] {
        assert!(!exported.contains(secret));
    }
    Ok(())
}

#[tokio::test]
async fn early_data_during_validation_pauses_admission_without_disconnecting() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let websocket_url = format!("ws://{}", listener.local_addr()?);
    let harness_connection = tokio::spawn(connect_async(websocket_url));
    let (socket, _peer_addr) = listener.accept().await?;
    let environment_websocket = accept_async(socket).await?;
    let (mut harness_websocket, _response) = harness_connection.await??;

    let environment_identity = NoiseChannelIdentity::generate()?;
    let harness_identity = NoiseChannelIdentity::generate()?;
    let environment_task = tokio::spawn(run_multiplexed_environment(
        environment_websocket,
        ConnectionProcessor::new(ExecServerRuntimeOptions::new(
            std::env::current_exe()?,
            /*codex_linux_sandbox_exe*/ None,
        )?),
        ENVIRONMENT_ID.to_string(),
        EXECUTOR_REGISTRATION_ID.to_string(),
        environment_identity.clone(),
        BlockingValidator {
            calls: Arc::new(AtomicUsize::new(0)),
            release: Arc::new(Notify::new()),
        },
        /*admission*/ None,
    ));

    for attempt in 0..MAX_FAILED_NOISE_HANDSHAKES {
        let stream_id = format!("early-data-{attempt}");
        let prologue = noise_channel_prologue(ENVIRONMENT_ID, EXECUTOR_REGISTRATION_ID, &stream_id);
        let (_handshake, request) = InitiatorHandshake::start(
            &harness_identity,
            &environment_identity.public_key(),
            &prologue,
            b"authorization",
        )?;
        for frame in [
            RelayMessageFrame::handshake(stream_id.clone(), request),
            RelayMessageFrame::data(stream_id, /*seq*/ 0, vec![0], /*trace*/ None),
        ] {
            harness_websocket
                .send(Message::Binary(encode_relay_message_frame(&frame).into()))
                .await?;
        }
        let reset = timeout(
            Duration::from_secs(1),
            next_relay_frame(&mut harness_websocket),
        )
        .await??;
        assert_eq!(reset.validate()?, RelayFrameBodyKind::Reset);
    }

    harness_websocket.close(None).await?;
    assert_eq!(
        timeout(Duration::from_secs(1), environment_task).await??,
        RendezvousDisconnectReason::PeerClose,
    );
    Ok(())
}

type Harness = WebSocketStream<tokio::io::DuplexStream>;

async fn start_stream(
    socket: &mut Harness,
    stream: &str,
    identity: &NoiseChannelIdentity,
    validator: &Notify,
) -> Result<InitiatorHandshake> {
    let prologue = noise_channel_prologue(ENVIRONMENT_ID, EXECUTOR_REGISTRATION_ID, stream);
    let (handshake, request) = InitiatorHandshake::start(
        &NoiseChannelIdentity::generate()?,
        &identity.public_key(),
        &prologue,
        b"authorization",
    )?;
    validator.notify_one();
    let frame = RelayMessageFrame::handshake(stream.to_owned(), request);
    socket
        .send(Message::Binary(encode_relay_message_frame(&frame).into()))
        .await?;
    Ok(handshake)
}

async fn echo_socket(
    admission: Option<InboundAdmission>,
) -> Result<(
    Harness,
    NoiseChannelIdentity,
    Arc<Notify>,
    AbortOnDropHandle<RendezvousDisconnectReason>,
)> {
    let (client, server) = tokio::io::duplex(512);
    let ((socket, _), executor) = tokio::try_join!(
        tokio_tungstenite::client_async("ws://localhost", client),
        accept_async(server),
    )?;
    let identity = NoiseChannelIdentity::generate()?;
    let release = Arc::new(Notify::new());
    let task = AbortOnDropHandle::new(tokio::spawn(run_multiplexed_environment(
        executor,
        EchoMessages,
        ENVIRONMENT_ID.to_string(),
        EXECUTOR_REGISTRATION_ID.to_string(),
        identity.clone(),
        BlockingValidator {
            calls: Arc::new(AtomicUsize::new(0)),
            release: release.clone(),
        },
        admission,
    )));
    Ok((socket, identity, release, task))
}

#[tokio::test(start_paused = true)]
async fn active_stream_limit_resets_only_the_excess_stream() -> Result<()> {
    let (mut socket, identity, release, _task) = echo_socket(Some(InboundAdmission {
        budget: Arc::default(),
        authorized: Arc::default(),
        shutdown: Default::default(),
    }))
    .await?;
    let mut streams = Vec::new();
    for index in 1..=256 {
        // Stay below the inbound listener's handshake rate on the paused clock.
        tokio::time::advance(Duration::from_millis(40)).await;
        let stream_id = index.to_string();
        let handshake = start_stream(&mut socket, &stream_id, &identity, &release).await?;
        let reply = timeout(Duration::from_secs(1), next_relay_frame(&mut socket)).await??;
        assert_eq!(reply.stream_id, stream_id);
        assert_eq!(
            reply.validate()?,
            RelayFrameBodyKind::Handshake,
            "stream {index}"
        );
        streams.push((
            stream_id,
            handshake.finish(&reply.into_handshake_payload()?)?,
        ));
    }

    start_stream(&mut socket, "excess", &identity, &release).await?;
    let rejected = timeout(Duration::from_secs(1), next_relay_frame(&mut socket)).await??;
    assert_eq!(rejected.stream_id, "excess");
    assert_eq!(rejected.validate()?, RelayFrameBodyKind::Reset);

    // The rejection must not evict an established stream.
    let payload = frame_jsonrpc_message(&JSONRPCMessage::Response(JSONRPCResponse {
        id: RequestId::Integer(1),
        result: serde_json::json!("ok"),
    }))?;
    for (stream_id, mut stream) in streams {
        let frame = RelayMessageFrame::data(
            stream_id.clone(),
            /*seq*/ 0,
            stream.encrypt(&payload)?,
            /*trace*/ None,
        );
        socket
            .send(Message::Binary(encode_relay_message_frame(&frame).into()))
            .await?;
        let echo = timeout(Duration::from_secs(1), next_relay_frame(&mut socket)).await??;
        assert_eq!(echo.stream_id, stream_id);
        assert_eq!(stream.decrypt(&echo.into_data()?.payload)?, payload);
    }

    let reset = RelayMessageFrame::reset("1".to_string(), "done".to_string());
    socket
        .send(Message::Binary(encode_relay_message_frame(&reset).into()))
        .await?;
    let replacement = start_stream(&mut socket, "replacement", &identity, &release).await?;
    let reply = timeout(Duration::from_secs(1), next_relay_frame(&mut socket)).await??;
    assert_eq!(reply.stream_id, "replacement");
    replacement.finish(&reply.into_handshake_payload()?)?;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_burst_on_one_stream_leaves_room_for_a_new_handshake() -> Result<()> {
    // Each echo fits in one Noise record but exceeds the pipe capacity. With
    // the reader paused, the first echo stalls in the physical writer.
    let (mut socket, identity, release, _task) = echo_socket(/*admission*/ None).await?;
    let handshake = start_stream(&mut socket, "busy", &identity, &release).await?;
    let mut busy = handshake.finish(
        &next_relay_frame(&mut socket)
            .await?
            .into_handshake_payload()?,
    )?;
    let payload = frame_jsonrpc_message(&JSONRPCMessage::Response(JSONRPCResponse {
        id: RequestId::Integer(1),
        result: serde_json::Value::String("x".repeat(1024)),
    }))?;
    let count = crate::connection::CHANNEL_CAPACITY as u32 + 2;
    for seq in 0..count {
        let frame = RelayMessageFrame::data(
            "busy".to_string(),
            seq,
            busy.encrypt(&payload)?,
            /*trace*/ None,
        );
        socket
            .send(Message::Binary(encode_relay_message_frame(&frame).into()))
            .await?;
    }
    // Advance paused time only after all runnable tasks have yielded on I/O.
    tokio::time::sleep(Duration::from_millis(1)).await;
    let mut joining = Some(start_stream(&mut socket, "joining", &identity, &release).await?);
    tokio::time::sleep(Duration::from_millis(1)).await;

    let mut received = 0;
    while received < count || joining.is_some() {
        let frame = timeout(Duration::from_secs(1), next_relay_frame(&mut socket)).await??;
        if frame.stream_id == "joining" {
            // At most one record being flushed and one waiting in the FIFO.
            assert!(received <= 2, "handshake waited behind {received} records");
            joining
                .take()
                .expect("one handshake")
                .finish(&frame.into_handshake_payload()?)?;
        } else {
            assert_eq!(frame.stream_id, "busy");
            let data = frame.into_data()?;
            assert_eq!(data.seq, received);
            assert_eq!(busy.decrypt(&data.payload)?, payload);
            received += 1;
        }
    }
    assert_eq!(received, count);
    Ok(())
}

// An echo exceeds the duplex pipe, so the first write stalls until we read.
// Each existing stream can then have one additional record in the shared FIFO.
#[tokio::test(start_paused = true)]
async fn busy_streams_leave_room_for_the_last_handshake() -> Result<()> {
    let (mut socket, identity, release, _task) = echo_socket(/*admission*/ None).await?;
    let mut streams = Vec::new();
    for i in 0..MAX_ACTIVE_NOISE_RELAY_STREAMS - 1 {
        let id = i.to_string();
        let handshake = start_stream(&mut socket, &id, &identity, &release).await?;
        let reply = timeout(Duration::from_secs(1), next_relay_frame(&mut socket)).await??;
        assert_eq!(reply.stream_id, id);
        streams.push(handshake.finish(&reply.into_handshake_payload()?)?);
    }

    let payload = frame_jsonrpc_message(&JSONRPCMessage::Response(JSONRPCResponse {
        id: RequestId::Integer(1),
        result: serde_json::Value::String("x".repeat(1024)),
    }))?;
    for (i, stream) in streams.iter_mut().enumerate() {
        let records = if i == 0 { 2 } else { 1 };
        for seq in 0..records {
            let frame = RelayMessageFrame::data(
                i.to_string(),
                seq,
                stream.encrypt(&payload)?,
                /*trace*/ None,
            );
            socket
                .send(Message::Binary(encode_relay_message_frame(&frame).into()))
                .await?;
        }
    }
    // Paused time only advances once the runnable tasks have blocked.
    tokio::time::sleep(Duration::from_millis(1)).await;
    let joining = start_stream(&mut socket, "joining", &identity, &release).await?;
    tokio::time::sleep(Duration::from_millis(1)).await;

    // The handshake follows the queued data and must not displace it.
    for _ in 0..=streams.len() {
        let frame = timeout(Duration::from_secs(1), next_relay_frame(&mut socket)).await??;
        let i: usize = frame.stream_id.parse()?;
        assert_eq!(streams[i].decrypt(&frame.into_data()?.payload)?, payload);
    }
    let reply = timeout(Duration::from_secs(1), next_relay_frame(&mut socket)).await??;
    assert_eq!(reply.stream_id, "joining");
    let mut stream = joining.finish(&reply.into_handshake_payload()?)?;
    let frame = RelayMessageFrame::data(
        "joining".to_string(),
        /*seq*/ 0,
        stream.encrypt(&payload)?,
        /*trace*/ None,
    );
    socket
        .send(Message::Binary(encode_relay_message_frame(&frame).into()))
        .await?;
    let echo = timeout(Duration::from_secs(1), next_relay_frame(&mut socket)).await??;
    assert_eq!(echo.stream_id, "joining");
    assert_eq!(stream.decrypt(&echo.into_data()?.payload)?, payload);
    Ok(())
}
