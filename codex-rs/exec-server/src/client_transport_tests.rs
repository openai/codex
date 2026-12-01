use std::collections::VecDeque;
use std::future::Future;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::Result;
use codex_exec_server_protocol::JSONRPCMessage;
use codex_exec_server_protocol::JSONRPCResponse;
use futures::FutureExt;
use futures::SinkExt;
use futures::StreamExt;
use futures::future::BoxFuture;
use pretty_assertions::assert_eq;
use test_case::test_case;
use tokio::io::AsyncBufReadExt;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::io::BufReader;
use tokio::io::duplex;
use tokio::net::TcpListener;
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio::time::Instant;
use tokio::time::timeout;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::accept_async;
use tokio_tungstenite::tungstenite::Message;
use tracing::instrument::WithSubscriber;
use tracing_subscriber::layer::SubscriberExt;

use super::ExecServerClient;
use super::ExecServerReconnectStrategy;
use super::INITIAL_REGISTRY_MAX_RETRIES;
use super::INITIAL_REGISTRY_OPERATION_TIMEOUT;
use super::PROVISIONED_ENVIRONMENT_CONNECT_TIMEOUT;
use super::REGISTRY_REQUEST_TIMEOUT;
use super::SPECULATIVE_NOISE_RETRY_TIMEOUT;
use super::initial_noise_args;
use crate::ExecServerError;
use crate::NoiseChannelIdentity;
use crate::NoiseChannelPublicKey;
use crate::NoiseRendezvousConnectArgs;
use crate::NoiseRendezvousConnectBundle;
use crate::NoiseRendezvousConnectProvider;
use crate::client::NoiseInitializeContext;
use crate::client_api::DEFAULT_REMOTE_EXEC_SERVER_CONNECT_TIMEOUT;
use crate::client_api::DEFAULT_REMOTE_EXEC_SERVER_INITIALIZE_TIMEOUT;
use crate::client_api::Deferred;
use crate::client_api::DeferredEnvironmentReadiness;
use crate::client_api::ExecServerClientConnectOptions;
use crate::client_api::ExecServerTransportParams;
use crate::connection::JsonRpcConnection;
use crate::noise_channel::PendingResponderHandshake;
use crate::noise_channel::noise_channel_prologue;
use crate::noise_relay::message_framing::JsonRpcMessageDecoder;
use crate::noise_relay::message_framing::frame_jsonrpc_message;
use crate::protocol::INITIALIZE_METHOD;
use crate::protocol::InitializeResponse;
use crate::relay::RelayFrameBodyKind;
use crate::relay::decode_relay_message_frame;
use crate::relay::encode_relay_message_frame;
use crate::relay_proto::RelayMessageFrame;

#[derive(Default)]
struct SequenceNoiseConnectProvider {
    bundles:
        Mutex<VecDeque<BoxFuture<'static, Result<NoiseRendezvousConnectBundle, ExecServerError>>>>,
    returned_urls: Mutex<Vec<String>>,
    requested_keys: Mutex<Vec<NoiseChannelPublicKey>>,
}

impl SequenceNoiseConnectProvider {
    fn push_response(
        &self,
        response: impl Future<Output = Result<NoiseRendezvousConnectBundle, ExecServerError>>
        + Send
        + 'static,
    ) {
        self.bundles.lock().unwrap().push_back(response.boxed());
    }

    fn push_error(&self, error: ExecServerError) {
        self.push_response(futures::future::ready(Err(error)));
    }

    fn push_pending(&self) {
        self.push_response(futures::future::pending());
    }

    fn request_count(&self) -> usize {
        self.requested_keys.lock().unwrap().len()
    }

    fn assert_requested_identity(&self, identity: &NoiseChannelIdentity, requests: usize) {
        let keys = self.requested_keys.lock().unwrap();
        assert_eq!(*keys, vec![identity.public_key(); requests]);
    }

    fn returned_urls(&self) -> Vec<String> {
        self.returned_urls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    async fn connect(
        self: &Arc<Self>,
        identity: &NoiseChannelIdentity,
    ) -> Result<
        (
            super::JsonRpcConnection,
            super::ExecServerClientConnectOptions,
        ),
        ExecServerError,
    > {
        ExecServerClient::open_initial_noise_rendezvous_connection(
            self.as_ref(),
            identity,
            &codex_http_client::HttpClientFactory::new(
                codex_http_client::OutboundProxyPolicy::ReqwestDefault,
            ),
            /*provisioning_deadline*/ None,
            /*speculative*/ None,
        )
        .await
        .map(|(ready, _)| (ready.connection, ready.options))
    }

    async fn connect_provisioned(
        self: &Arc<Self>,
        identity: &NoiseChannelIdentity,
    ) -> Result<ExecServerClient, ExecServerError> {
        let (_readiness_tx, readiness) = watch::channel(Some(Ok(())));
        self.connect_deferred(
            identity, readiness, /*started*/ &mut None,
            /*provisioning_deadline*/ &mut None,
        )
        .await
    }

    async fn connect_deferred(
        self: &Arc<Self>,
        identity: &NoiseChannelIdentity,
        readiness: DeferredEnvironmentReadiness,
        started: &mut Option<Instant>,
        provisioning_deadline: &mut Option<Instant>,
    ) -> Result<ExecServerClient, ExecServerError> {
        ExecServerClient::connect_for_transport(
            ExecServerTransportParams::Deferred(Box::new(Deferred {
                readiness,
                transport: ExecServerTransportParams::NoiseRendezvous {
                    provider: self.clone(),
                    identity: identity.clone(),
                },
            })),
            codex_http_client::HttpClientFactory::new(
                codex_http_client::OutboundProxyPolicy::ReqwestDefault,
            ),
            started,
            provisioning_deadline,
        )
        .await
    }
}

impl NoiseRendezvousConnectProvider for SequenceNoiseConnectProvider {
    fn connect_bundle(
        &self,
        harness_public_key: NoiseChannelPublicKey,
    ) -> BoxFuture<'_, Result<NoiseRendezvousConnectBundle, ExecServerError>> {
        self.requested_keys.lock().unwrap().push(harness_public_key);
        let response = self
            .bundles
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop_front()
            .expect("test Noise provider exhausted");
        Box::pin(async move {
            let result = response.await;
            if let Ok(bundle) = &result {
                self.returned_urls
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(bundle.websocket_url.clone());
            }
            result
        })
    }
}

fn test_bundle(websocket_url: String) -> Result<NoiseRendezvousConnectBundle> {
    Ok(NoiseRendezvousConnectBundle {
        http_headers: Default::default(),
        websocket_url,
        environment_id: "environment".to_string(),
        executor_registration_id: "registration".to_string(),
        executor_public_key: NoiseChannelIdentity::generate()?.public_key(),
        harness_key_authorization: "authorization".to_string(),
    })
}

fn registry_error(status: http::StatusCode, code: &str) -> ExecServerError {
    ExecServerError::EnvironmentRegistryHttp {
        status,
        code: Some(code.to_string()),
        message: "registry unavailable".to_string(),
    }
}

enum EarlySocket {
    TransientFailures,
    OldRegistration,
    Disconnected,
    Expired,
    ReconnectedDuringProvisioning,
    ReadyDuringHandshake,
}

/// Only a revalidated socket may initialize after provisioning.
#[test_case(EarlySocket::TransientFailures, 3; "reuses socket after offline and interrupted handshake")]
#[test_case(EarlySocket::OldRegistration, 1; "initializes only the provisioned registration")]
#[test_case(EarlySocket::Disconnected, 1; "reopens disconnected socket after readiness")]
#[test_case(EarlySocket::Expired, 1; "closes idle socket at cutoff and connects on late readiness")]
#[test_case(EarlySocket::ReconnectedDuringProvisioning, 2; "replaces socket while provisioning")]
#[test_case(EarlySocket::ReadyDuringHandshake, 1; "revalidates in flight handshake")]
#[tokio::test]
async fn deferred_noise_connection(early_socket: EarlySocket, early_requests: usize) -> Result<()> {
    async fn next_frame(websocket: &mut WebSocketStream<TcpStream>) -> Result<Message> {
        loop {
            match websocket.next().await.transpose()? {
                Some(Message::Ping(_)) => websocket.flush().await?,
                Some(message) => return Ok(message),
                None => anyhow::bail!("websocket closed"),
            }
        }
    }

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let websocket_url = format!("ws://{}", listener.local_addr()?);
    let executor = NoiseChannelIdentity::generate()?;
    let provider = Arc::new(SequenceNoiseConnectProvider::default());
    // An offline registry and an interrupted handshake both precede the same
    // successful handoff. Exercise both retries on the path to that handoff.
    if matches!(early_socket, EarlySocket::TransientFailures) {
        provider.push_error(registry_error(
            http::StatusCode::CONFLICT,
            "environment_offline",
        ));
    }
    if matches!(
        early_socket,
        EarlySocket::TransientFailures | EarlySocket::ReconnectedDuringProvisioning
    ) {
        let mut bundle = test_bundle(websocket_url.clone())?;
        bundle.executor_public_key = executor.public_key();
        provider.push_response(async { Ok(bundle) });
    }
    let early_registration = if matches!(early_socket, EarlySocket::OldRegistration) {
        "old"
    } else {
        "registration"
    };
    let mut early_bundle = test_bundle(websocket_url.clone())?;
    early_bundle.executor_registration_id = early_registration.to_string();
    early_bundle.executor_public_key = executor.public_key();
    provider.push_response(async { Ok(early_bundle) });

    let revalidated = Arc::new(tokio::sync::Notify::new());
    let notify_revalidated = Arc::clone(&revalidated);
    let mut current_bundle = test_bundle(websocket_url)?;
    current_bundle.executor_public_key = executor.public_key();
    provider.push_response(async move {
        notify_revalidated.notify_one();
        Ok(current_bundle)
    });
    let identity = NoiseChannelIdentity::generate()?;
    let (readiness_tx, readiness) = watch::channel(None);
    let accept_handshake = async |registration: &str| {
        let (socket, _) = listener.accept().await?;
        let mut websocket = accept_async(socket).await?;
        let resume = next_frame(&mut websocket).await?.into_data();
        let stream_id = decode_relay_message_frame(&resume)?.stream_id;
        let request = next_frame(&mut websocket).await?.into_data();
        let request = decode_relay_message_frame(&request)?.into_handshake_payload()?;
        if matches!(early_socket, EarlySocket::ReadyDuringHandshake) {
            provider.assert_requested_identity(&identity, early_requests);
            readiness_tx.send(Some(Ok(())))?;
            // Hold the handshake response until the ready path refreshes the bundle.
            revalidated.notified().await;
        }
        let prologue = noise_channel_prologue("environment", registration, &stream_id);
        let (transport, response) =
            PendingResponderHandshake::read_request(&executor, &prologue, &request)?.complete()?;
        let handshake = RelayMessageFrame::handshake(stream_id.clone(), response);
        websocket
            .send(Message::Binary(
                encode_relay_message_frame(&handshake).into(),
            ))
            .await?;
        anyhow::Ok((websocket, transport, stream_id))
    };

    let server = async {
        if matches!(early_socket, EarlySocket::TransientFailures) {
            let (socket, _) = listener.accept().await?;
            let mut websocket = accept_async(socket).await?;
            let _resume = next_frame(&mut websocket).await?;
            let _handshake = next_frame(&mut websocket).await?;
            websocket.close(None).await?;
        }
        let (mut websocket, mut transport, mut stream_id) =
            accept_handshake(early_registration).await?;
        if !matches!(early_socket, EarlySocket::ReadyDuringHandshake) {
            // A Pong proves the harness has completed Noise and entered its transport loop.
            let ping = bytes::Bytes::from_static(b"handshake complete");
            websocket.send(Message::Ping(ping.clone())).await?;
            assert_eq!(next_frame(&mut websocket).await?, Message::Pong(ping));
        }
        if matches!(early_socket, EarlySocket::Expired) {
            // The original socket must still work past the old five-minute cutoff.
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(9 * 60)).await;
            tokio::time::resume();
            let ping = bytes::Bytes::from_static(b"still waiting on setup");
            websocket.send(Message::Ping(ping.clone())).await?;
            assert_eq!(next_frame(&mut websocket).await?, Message::Pong(ping));

            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(60)).await;
            tokio::time::resume();
            // The peer must see the socket close while readiness is still pending.
            assert!(matches!(
                next_frame(&mut websocket).await,
                Err(_) | Ok(Message::Close(_))
            ));
        }
        if matches!(
            early_socket,
            EarlySocket::Disconnected | EarlySocket::ReconnectedDuringProvisioning
        ) {
            // A relay reset makes the transport publish its disconnect before dropping the socket.
            let reset = RelayMessageFrame::reset(stream_id.clone(), "reset".to_string());
            websocket
                .send(Message::Binary(encode_relay_message_frame(&reset).into()))
                .await?;
            assert!(matches!(
                next_frame(&mut websocket).await,
                Err(_) | Ok(Message::Close(_))
            ));
        }
        if matches!(early_socket, EarlySocket::ReconnectedDuringProvisioning) {
            (websocket, transport, stream_id) = accept_handshake("registration").await?;
            let ping = bytes::Bytes::from_static(b"replacement handshake complete");
            websocket.send(Message::Ping(ping.clone())).await?;
            assert_eq!(next_frame(&mut websocket).await?, Message::Pong(ping));
        }
        if !matches!(early_socket, EarlySocket::ReadyDuringHandshake) {
            provider.assert_requested_identity(&identity, early_requests);
            readiness_tx.send(Some(Ok(())))?;
        }
        let mut old_socket = None;
        if matches!(
            early_socket,
            EarlySocket::OldRegistration | EarlySocket::Disconnected | EarlySocket::Expired
        ) {
            if matches!(early_socket, EarlySocket::OldRegistration) {
                old_socket = Some(websocket);
            }
            (websocket, transport, stream_id) = accept_handshake("registration").await?;
        }

        // Answer only initialize. Startup must complete even when metadata is
        // absent and the peer never answers an environment/info request.
        let message = next_frame(&mut websocket).await?.into_data();
        let data = decode_relay_message_frame(&message)?.into_data()?;
        let messages = JsonRpcMessageDecoder::default().push(&transport.decrypt(&data.payload)?)?;
        let [JSONRPCMessage::Request(request)] = messages.as_slice() else {
            anyhow::bail!("expected initialize, got {messages:?}");
        };
        assert_eq!(request.method, INITIALIZE_METHOD);
        let response = JSONRPCMessage::Response(JSONRPCResponse {
            id: request.id.clone(),
            result: serde_json::to_value(InitializeResponse {
                session_id: "session".to_string(),
                environment_info: None,
            })?,
        });
        let ciphertext = transport.encrypt(&frame_jsonrpc_message(&response)?)?;
        let frame =
            RelayMessageFrame::data(stream_id, /*seq*/ 0, ciphertext, /*trace*/ None);
        websocket
            .send(Message::Binary(encode_relay_message_frame(&frame).into()))
            .await?;
        if let Some(mut old_socket) = old_socket {
            // Read through shutdown so even a queued initialize on the old socket fails the test.
            assert!(matches!(
                next_frame(&mut old_socket).await,
                Err(_) | Ok(Message::Close(_))
            ));
        }
        anyhow::Ok(websocket)
    };
    let connect = async {
        let client = provider
            .connect_deferred(
                &identity, readiness, /*started*/ &mut None,
                /*provisioning_deadline*/ &mut None,
            )
            .await?;
        anyhow::Ok(client)
    };
    let mut test_timeout = Duration::from_secs(10);
    if matches!(early_socket, EarlySocket::Expired) {
        test_timeout += SPECULATIVE_NOISE_RETRY_TIMEOUT;
    }
    timeout(test_timeout, async { tokio::try_join!(connect, server) }).await??;
    provider.assert_requested_identity(&identity, early_requests + 1);
    Ok(())
}

#[tokio::test]
async fn noise_handshake_distinguishes_invalid_replies_from_resets() -> Result<()> {
    #[derive(Clone, Copy)]
    enum Reply {
        Text,
        InvalidHandshake,
        Reset,
    }
    for reply in [Reply::Text, Reply::InvalidHandshake, Reply::Reset] {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let websocket_url = format!("ws://{}", listener.local_addr()?);
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await?;
            let mut websocket = accept_async(socket).await?;
            let Message::Binary(resume) = websocket.next().await.unwrap()? else {
                anyhow::bail!("expected resume frame");
            };
            let stream_id = decode_relay_message_frame(&resume)?.stream_id;
            let _handshake = websocket.next().await.unwrap()?;
            let response = match reply {
                Reply::Text => Message::Text("untrusted text".into()),
                Reply::InvalidHandshake => {
                    let frame = RelayMessageFrame::handshake(stream_id, vec![1]);
                    Message::Binary(encode_relay_message_frame(&frame).into())
                }
                Reply::Reset => {
                    let frame = RelayMessageFrame::reset(stream_id, "untrusted reason".to_string());
                    Message::Binary(encode_relay_message_frame(&frame).into())
                }
            };
            websocket.send(response).await?;
            anyhow::Ok(())
        });
        let args = initial_noise_args(
            test_bundle(websocket_url)?,
            &NoiseChannelIdentity::generate()?,
            &codex_http_client::HttpClientFactory::new(
                codex_http_client::OutboundProxyPolicy::ReqwestDefault,
            ),
        );
        let error = ExecServerClient::connect_noise_rendezvous(args)
            .await
            .err()
            .expect("invalid handshake response must fail");
        assert_eq!(
            error.is_retryable_preparation_error(),
            matches!(reply, Reply::Reset)
        );
        match (reply, error) {
            (Reply::Text, ExecServerError::Protocol(reason)) => {
                assert_eq!(
                    reason,
                    "Noise relay transport expects binary protobuf frames"
                );
            }
            (Reply::InvalidHandshake, ExecServerError::Protocol(reason)) => {
                assert!(reason.starts_with("Noise relay handshake failed"));
            }
            (Reply::Reset, ExecServerError::Disconnected(reason)) => {
                assert_eq!(
                    reason,
                    "Noise harness handshake failed before connection became ready: Noise relay stream reset"
                );
            }
            (_, error) => anyhow::bail!("unexpected handshake error: {error:?}"),
        }
        server.await??;
    }
    Ok(())
}

#[tokio::test]
async fn noise_admission_headers_are_rejected_before_dialing_plaintext() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let mut bundle = test_bundle(format!("ws://{}", listener.local_addr()?))?;
    bundle.http_headers.insert(
        http::header::AUTHORIZATION,
        http::HeaderValue::from_static("fake-token"),
    );
    let result = ExecServerClient::open_noise_rendezvous_connection(NoiseRendezvousConnectArgs {
        bundle,
        harness_identity: NoiseChannelIdentity::generate()?,
        client_name: "test".to_string(),
        connect_timeout: std::time::Duration::from_secs(1),
        initialize_timeout: std::time::Duration::from_secs(1),
        resume_session_id: None,
        http_client_factory: codex_http_client::HttpClientFactory::new(
            codex_http_client::OutboundProxyPolicy::ReqwestDefault,
        ),
    })
    .await;
    assert!(matches!(result, Err(ExecServerError::Protocol(_))));
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(10), listener.accept())
            .await
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn noise_handshake_uses_initialize_timeout() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let websocket_url = format!("ws://{}", listener.local_addr()?);
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await?;
        let mut websocket = accept_async(socket).await?;
        // Drain the frames sent before the harness waits for the responder,
        // then verify that a timed-out readiness wait closes the socket.
        let Some(Ok(Message::Binary(resume))) = websocket.next().await else {
            anyhow::bail!("expected resume frame");
        };
        let stream_id = decode_relay_message_frame(&resume)?.stream_id;
        assert!(websocket.next().await.is_some());
        let closed =
            tokio::time::timeout(std::time::Duration::from_secs(1), websocket.next()).await?;
        assert!(
            matches!(closed, None | Some(Ok(Message::Close(_))) | Some(Err(_))),
            "timed-out Noise handshake must close its websocket"
        );
        anyhow::Ok(stream_id)
    });
    let initialize_timeout = std::time::Duration::from_millis(1);
    let opened = ExecServerClient::open_noise_rendezvous_connection(NoiseRendezvousConnectArgs {
        bundle: NoiseRendezvousConnectBundle {
            http_headers: Default::default(),
            websocket_url,
            environment_id: "environment".to_string(),
            executor_registration_id: "registration".to_string(),
            executor_public_key: NoiseChannelIdentity::generate()?.public_key(),
            harness_key_authorization: "authorization".to_string(),
        },
        harness_identity: NoiseChannelIdentity::generate()?,
        client_name: "test".to_string(),
        connect_timeout: DEFAULT_REMOTE_EXEC_SERVER_CONNECT_TIMEOUT,
        initialize_timeout,
        resume_session_id: None,
        http_client_factory: codex_http_client::HttpClientFactory::new(
            codex_http_client::OutboundProxyPolicy::ReqwestDefault,
        ),
    })
    .await?;

    let stream_id = opened.stream_id.clone();
    let mut log_file = tempfile::tempfile()?;
    let writer = log_file.try_clone()?;
    let subscriber = tracing_subscriber::registry().with(
        tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .with_writer(move || writer.try_clone().expect("clone log file")),
    );
    let error = ExecServerClient::finish_noise_rendezvous_connection(opened)
        .with_subscriber(subscriber)
        .await
        .err()
        .expect("stalled Noise handshake must time out");
    assert!(matches!(
        error,
        ExecServerError::InitializeTimedOut { timeout } if timeout == initialize_timeout
    ));

    assert_eq!(server.await??, stream_id);
    std::io::Seek::rewind(&mut log_file)?;
    let mut logs = String::new();
    std::io::Read::read_to_string(&mut log_file, &mut logs)?;
    for field in [
        "noise_reason=\"timeout\"",
        "environment_id=environment",
        "executor_registration_id=registration",
        "elapsed_ms=",
        &stream_id,
    ] {
        assert!(logs.contains(field), "missing {field} in {logs}");
    }
    Ok(())
}

#[tokio::test]
async fn cancelling_noise_handshake_closes_websocket() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let websocket_url = format!("ws://{}", listener.local_addr()?);
    let (handshake_seen_tx, handshake_seen_rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await?;
        let mut websocket = accept_async(socket).await?;
        for _ in 0..2 {
            assert!(matches!(
                websocket.next().await,
                Some(Ok(Message::Binary(_)))
            ));
        }
        handshake_seen_tx
            .send(())
            .expect("handshake should be pending");
        let closed =
            tokio::time::timeout(std::time::Duration::from_secs(1), websocket.next()).await?;
        assert!(matches!(
            closed,
            None | Some(Ok(Message::Close(_))) | Some(Err(_))
        ));
        anyhow::Ok(())
    });

    let opened = ExecServerClient::open_noise_rendezvous_connection(NoiseRendezvousConnectArgs {
        bundle: test_bundle(websocket_url)?,
        harness_identity: NoiseChannelIdentity::generate()?,
        client_name: "test".to_string(),
        connect_timeout: DEFAULT_REMOTE_EXEC_SERVER_CONNECT_TIMEOUT,
        initialize_timeout: DEFAULT_REMOTE_EXEC_SERVER_INITIALIZE_TIMEOUT,
        resume_session_id: Some("session".to_string()),
        http_client_factory: codex_http_client::HttpClientFactory::new(
            codex_http_client::OutboundProxyPolicy::ReqwestDefault,
        ),
    })
    .await?;
    {
        let handshake = ExecServerClient::finish_noise_rendezvous_connection(opened);
        tokio::pin!(handshake);
        tokio::select! {
            biased;
            _ = &mut handshake => anyhow::bail!("expected a pending Noise handshake"),
            result = handshake_seen_rx => result?,
        }
    }
    server.await??;
    Ok(())
}

#[tokio::test]
async fn deferred_initialize_timeout_reports_configured_budget() {
    let (client_stdin, server_reader) = duplex(1 << 20);
    let (server_writer, client_stdout) = duplex(1 << 20);
    let server = tokio::spawn(async move {
        let _server_writer = server_writer;
        let mut lines = BufReader::new(server_reader).lines();
        let line = lines
            .next_line()
            .await
            .expect("initialize read should succeed")
            .expect("initialize request should arrive");
        let request: JSONRPCMessage =
            serde_json::from_str(&line).expect("initialize request should parse");
        assert!(
            matches!(
                request,
                JSONRPCMessage::Request(ref request) if request.method == INITIALIZE_METHOD
            ),
            "expected initialize request, got {request:?}"
        );
        futures::future::pending::<()>().await;
    });
    let configured_timeout = std::time::Duration::from_secs(10);
    let error = ExecServerClient::connect_with_recovery_and_noise_context(
        JsonRpcConnection::from_stdio(
            client_stdout,
            client_stdin,
            "timeout-test-client".to_string(),
        ),
        ExecServerClientConnectOptions {
            client_name: "timeout-test-client".to_string(),
            initialize_timeout: std::time::Duration::from_millis(1),
            resume_session_id: None,
        },
        /*reconnect_strategy*/ None,
        NoiseInitializeContext {
            executor_registration_id: "registration".to_string(),
            span: tracing::info_span!("codex.exec_server.request"),
            timeout_for_error: configured_timeout,
        },
    )
    .await
    .err()
    .expect("initialize RPC must time out");
    assert!(matches!(
        error,
        ExecServerError::InitializeTimedOut { timeout } if timeout == configured_timeout
    ));
    server.abort();
    let _ = server.await;
}

#[tokio::test(start_paused = true)]
async fn shared_startup_does_not_restart_exhausted_registry_retries() -> Result<()> {
    let provider = Arc::new(SequenceNoiseConnectProvider::default());
    for _ in 0..=INITIAL_REGISTRY_MAX_RETRIES {
        provider.push_error(registry_error(
            http::StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
        ));
    }
    let client = crate::client::LazyRemoteExecServerClient::new(
        ExecServerTransportParams::NoiseRendezvous {
            provider: provider.clone(),
            identity: NoiseChannelIdentity::generate()?,
        },
        codex_http_client::HttpClientFactory::new(
            codex_http_client::OutboundProxyPolicy::ReqwestDefault,
        ),
    );
    let started = tokio::time::Instant::now();
    let (ready, first, second) =
        tokio::join!(client.wait_until_ready(), client.get(), client.get());
    assert!(ready.is_err());
    assert!(first.is_err());
    assert!(second.is_err());
    assert_eq!(
        provider.request_count(),
        INITIAL_REGISTRY_MAX_RETRIES as usize + 1
    );
    assert!(started.elapsed() <= INITIAL_REGISTRY_OPERATION_TIMEOUT);
    Ok(())
}

#[tokio::test]
async fn startup_retry_allows_registry_phase_to_finish_after_grace() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let provider = Arc::new(SequenceNoiseConnectProvider::default());
    let bundle = test_bundle(format!("ws://{}", listener.local_addr()?))?;
    provider.push_response(async move { Ok(bundle) });
    provider.push_response(async {
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        Err(ExecServerError::Protocol(
            "registry phase finished".to_string(),
        ))
    });
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        socket
            .write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n")
            .await
            .unwrap();
    });
    let client = crate::client::LazyRemoteExecServerClient::new(
        ExecServerTransportParams::NoiseRendezvous {
            provider: provider.clone(),
            identity: NoiseChannelIdentity::generate()?,
        },
        codex_http_client::HttpClientFactory::new(
            codex_http_client::OutboundProxyPolicy::ReqwestDefault,
        ),
    );
    let error = client.get().await.err().expect("registry error");
    assert!(
        error.to_string().contains("registry phase finished"),
        "{error}"
    );
    assert_eq!(provider.request_count(), 2);
    server.await?;
    Ok(())
}

#[tokio::test]
async fn initial_registry_auth_failure_remains_shared_by_readiness_and_get() -> Result<()> {
    let provider = Arc::new(SequenceNoiseConnectProvider::default());
    provider.push_error(ExecServerError::EnvironmentRegistryAuth(
        "expired".to_string(),
    ));
    let client = crate::client::LazyRemoteExecServerClient::new(
        ExecServerTransportParams::NoiseRendezvous {
            provider: provider.clone(),
            identity: NoiseChannelIdentity::generate()?,
        },
        codex_http_client::HttpClientFactory::new(
            codex_http_client::OutboundProxyPolicy::ReqwestDefault,
        ),
    );
    assert!(
        client
            .wait_until_ready()
            .await
            .err()
            .unwrap()
            .to_string()
            .contains("expired")
    );
    assert!(
        client
            .get()
            .await
            .err()
            .unwrap()
            .to_string()
            .contains("expired")
    );
    assert_eq!(provider.request_count(), 1);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn initial_noise_connection_bounds_offline_retries() -> Result<()> {
    let sequence = Arc::new(SequenceNoiseConnectProvider::default());
    for _ in 0..=INITIAL_REGISTRY_MAX_RETRIES {
        sequence.push_error(registry_error(
            http::StatusCode::CONFLICT,
            "environment_offline",
        ));
    }
    let identity = NoiseChannelIdentity::generate()?;
    let started = tokio::time::Instant::now();
    let error = sequence
        .connect(&identity)
        .await
        .err()
        .expect("offline retries must end");

    assert!(crate::client::is_environment_offline_error(&error));
    let requests = sequence.request_count();
    assert!((4..=INITIAL_REGISTRY_MAX_RETRIES as usize + 1).contains(&requests));
    sequence.assert_requested_identity(&identity, requests);
    assert!(started.elapsed() <= INITIAL_REGISTRY_OPERATION_TIMEOUT);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn initial_noise_connection_bounds_a_stalled_retry_request() -> Result<()> {
    let sequence = Arc::new(SequenceNoiseConnectProvider::default());
    sequence.push_error(registry_error(
        http::StatusCode::CONFLICT,
        "environment_offline",
    ));
    for _ in 0..INITIAL_REGISTRY_MAX_RETRIES {
        sequence.push_pending();
    }
    let identity = NoiseChannelIdentity::generate()?;
    let started = tokio::time::Instant::now();
    let error = sequence
        .connect(&identity)
        .await
        .err()
        .expect("stalled retry must time out");

    assert!(matches!(
        error,
        ExecServerError::EnvironmentRegistryRequest(error) if error.is_timeout()
    ));
    assert_eq!(started.elapsed(), INITIAL_REGISTRY_OPERATION_TIMEOUT);
    let requests = sequence.request_count();
    assert!((2..=3).contains(&requests));
    sequence.assert_requested_identity(&identity, requests);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn initial_noise_connection_bounds_a_stalled_initial_request() -> Result<()> {
    let sequence = Arc::new(SequenceNoiseConnectProvider::default());
    for _ in 0..=INITIAL_REGISTRY_MAX_RETRIES {
        sequence.push_pending();
    }
    let identity = NoiseChannelIdentity::generate()?;
    let started = tokio::time::Instant::now();

    let error = sequence
        .connect(&identity)
        .await
        .err()
        .expect("stalled initial request must time out");

    assert!(matches!(
        error,
        ExecServerError::EnvironmentRegistryRequest(error) if error.is_timeout()
    ));
    assert_eq!(started.elapsed(), INITIAL_REGISTRY_OPERATION_TIMEOUT);
    let requests = sequence.request_count();
    assert!((2..=3).contains(&requests));
    sequence.assert_requested_identity(&identity, requests);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn initial_noise_connection_retries_a_stalled_initial_request() -> Result<()> {
    let sequence = Arc::new(SequenceNoiseConnectProvider::default());
    sequence.push_pending();
    sequence.push_error(registry_error(http::StatusCode::FORBIDDEN, "forbidden"));
    let identity = NoiseChannelIdentity::generate()?;
    let started = tokio::time::Instant::now();

    let error = sequence
        .connect(&identity)
        .await
        .err()
        .expect("terminal response must stop the retry sequence");

    assert!(matches!(
        error,
        ExecServerError::EnvironmentRegistryHttp {
            status: http::StatusCode::FORBIDDEN,
            ..
        }
    ));
    assert!(started.elapsed() >= REGISTRY_REQUEST_TIMEOUT);
    assert!(started.elapsed() < INITIAL_REGISTRY_OPERATION_TIMEOUT);
    sequence.assert_requested_identity(&identity, /*requests*/ 2);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn initial_noise_connection_retries_transient_registry_statuses() -> Result<()> {
    for status in [
        http::StatusCode::REQUEST_TIMEOUT,
        http::StatusCode::TOO_MANY_REQUESTS,
        http::StatusCode::INTERNAL_SERVER_ERROR,
        http::StatusCode::BAD_GATEWAY,
        http::StatusCode::SERVICE_UNAVAILABLE,
    ] {
        let sequence = Arc::new(SequenceNoiseConnectProvider::default());
        sequence.push_error(registry_error(status, "temporarily_unavailable"));
        sequence.push_error(registry_error(http::StatusCode::FORBIDDEN, "forbidden"));
        let identity = NoiseChannelIdentity::generate()?;

        let error = sequence
            .connect(&identity)
            .await
            .err()
            .expect("terminal response must stop the retry sequence");

        assert!(matches!(
            error,
            ExecServerError::EnvironmentRegistryHttp {
                status: http::StatusCode::FORBIDDEN,
                ..
            }
        ));
        sequence.assert_requested_identity(&identity, /*requests*/ 2);
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn initial_noise_connection_retries_registry_request_timeouts() -> Result<()> {
    let sequence = Arc::new(SequenceNoiseConnectProvider::default());
    sequence.push_error(ExecServerError::EnvironmentRegistryRequest(
        codex_http_client::RouteAwareRequestError::Timeout,
    ));
    sequence.push_error(registry_error(http::StatusCode::FORBIDDEN, "forbidden"));
    let identity = NoiseChannelIdentity::generate()?;

    let error = sequence
        .connect(&identity)
        .await
        .err()
        .expect("terminal response must stop the retry sequence");

    assert!(matches!(
        error,
        ExecServerError::EnvironmentRegistryHttp {
            status: http::StatusCode::FORBIDDEN,
            ..
        }
    ));
    sequence.assert_requested_identity(&identity, /*requests*/ 2);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn initial_noise_connection_does_not_retry_permanent_registry_errors() -> Result<()> {
    for (status, code) in [
        (http::StatusCode::UNAUTHORIZED, "unauthorized"),
        (http::StatusCode::FORBIDDEN, "forbidden"),
        (http::StatusCode::BAD_REQUEST, "bad_request"),
        (http::StatusCode::NOT_FOUND, "environment_not_found"),
        (http::StatusCode::CONFLICT, "registration_conflict"),
        (http::StatusCode::CONFLICT, "route_unavailable"),
    ] {
        // A terminal error must also stop a retry sequence already in progress.
        for initial_offline in [false, true] {
            let sequence = Arc::new(SequenceNoiseConnectProvider::default());
            if initial_offline {
                sequence.push_error(registry_error(
                    http::StatusCode::CONFLICT,
                    "environment_offline",
                ));
            }
            sequence.push_error(registry_error(status, code));
            let identity = NoiseChannelIdentity::generate()?;
            let error = sequence
                .connect(&identity)
                .await
                .err()
                .expect("other errors must propagate");
            assert!(
                matches!(error, ExecServerError::EnvironmentRegistryHttp { status: actual_status, code: Some(actual_code), .. } if actual_status == status && actual_code == code)
            );
            sequence.assert_requested_identity(&identity, 1 + usize::from(initial_offline));
        }
    }
    Ok(())
}

/// A permanent authorization failure stops speculative traffic. A later ready
/// report still gets an authoritative lookup under the normal startup policy.
#[tokio::test(start_paused = true)]
async fn deferred_noise_connection_stops_speculating_on_rejected_authorization() -> Result<()> {
    let sequence = Arc::new(SequenceNoiseConnectProvider::default());
    sequence.push_error(registry_error(http::StatusCode::FORBIDDEN, "forbidden"));
    sequence.push_error(registry_error(http::StatusCode::BAD_REQUEST, "bad_request"));
    let identity = NoiseChannelIdentity::generate()?;
    let (readiness_tx, readiness) = watch::channel(None);
    let mut started = None;
    let mut deadline = None;
    let mut connect =
        Box::pin(sequence.connect_deferred(&identity, readiness, &mut started, &mut deadline));

    assert!(
        timeout(SPECULATIVE_NOISE_RETRY_TIMEOUT, &mut connect)
            .await
            .is_err()
    );
    sequence.assert_requested_identity(&identity, /*requests*/ 1);
    readiness_tx.send(Some(Ok(())))?;
    let error = connect.await.err().expect("fresh lookup should fail");
    assert!(matches!(
        error,
        ExecServerError::EnvironmentRegistryHttp {
            status: http::StatusCode::BAD_REQUEST,
            ..
        }
    ));
    sequence.assert_requested_identity(&identity, /*requests*/ 2);
    Ok(())
}

/// The watch must interrupt a stalled retry immediately. Only a successful
/// provisioning result should initiate a fresh, authoritative lookup.
#[tokio::test(start_paused = true)]
async fn deferred_noise_connection_interrupts_stalled_retry_on_provisioning_result() -> Result<()> {
    for failed in [false, true] {
        let sequence = Arc::new(SequenceNoiseConnectProvider::default());
        sequence.push_error(registry_error(
            http::StatusCode::CONFLICT,
            "environment_offline",
        ));
        sequence.push_pending();
        sequence.push_error(registry_error(http::StatusCode::FORBIDDEN, "forbidden"));
        let identity = NoiseChannelIdentity::generate()?;
        let (readiness_tx, readiness) = watch::channel(None);
        let mut started = None;
        let mut provisioning_deadline = None;
        let mut connect = Box::pin(sequence.connect_deferred(
            &identity,
            readiness,
            &mut started,
            &mut provisioning_deadline,
        ));

        // The first lookup fails immediately, so the second request is still
        // pending one request timeout later because it started after backoff.
        assert!(
            timeout(REGISTRY_REQUEST_TIMEOUT, &mut connect)
                .await
                .is_err()
        );
        sequence.assert_requested_identity(&identity, /*requests*/ 2);
        let report = if failed {
            Err("setup failed".to_string())
        } else {
            Ok(())
        };
        readiness_tx.send(Some(report))?;
        let error = connect
            .now_or_never()
            .expect("provisioning must interrupt the lookup")
            .err()
            .expect("setup or the new lookup must fail");
        match error {
            ExecServerError::ProvisioningFailed(reason) if failed => {
                assert_eq!(reason, "setup failed")
            }
            ExecServerError::EnvironmentRegistryHttp { status, .. } if !failed => {
                assert_eq!(status, http::StatusCode::FORBIDDEN);
            }
            other => anyhow::bail!("unexpected failure: {other}"),
        }
        sequence.assert_requested_identity(&identity, if failed { 2 } else { 3 });
    }
    Ok(())
}

/// Speculation is bounded. Readiness triggers an immediate lookup with the full
/// offline retry budget, even when provisioning outlasts the speculative budget.
#[tokio::test(start_paused = true)]
async fn provisioned_noise_connection_bounds_offline_retries() -> Result<()> {
    let sequence = Arc::new(SequenceNoiseConnectProvider::default());
    // Enough responses to reach the deadline even at the shortest retry interval.
    for _ in 0..1024 {
        sequence.push_error(registry_error(
            http::StatusCode::CONFLICT,
            "environment_offline",
        ));
    }
    let identity = NoiseChannelIdentity::generate()?;
    let (readiness_tx, readiness) = watch::channel(None);
    let mut started = None;
    let mut provisioning_deadline = None;
    let mut connect = Box::pin(sequence.connect_deferred(
        &identity,
        readiness,
        &mut started,
        &mut provisioning_deadline,
    ));

    // Retries continue beyond minute five, stop at minute ten, and resume at readiness.
    let five_minutes = Duration::from_secs(5 * 60);
    assert!(timeout(five_minutes, &mut connect).await.is_err());
    let at_five_minutes = sequence.request_count();
    assert!(timeout(five_minutes, &mut connect).await.is_err());
    let at_cutoff = sequence.request_count();
    assert!(at_cutoff > at_five_minutes);
    assert!(
        timeout(Duration::from_secs(2 * 60), &mut connect)
            .await
            .is_err()
    );
    assert_eq!(sequence.request_count(), at_cutoff);

    let ready_at = Instant::now();
    readiness_tx.send(Some(Ok(())))?;
    assert!(connect.as_mut().now_or_never().is_none());
    assert_eq!(sequence.request_count(), at_cutoff + 1);
    let error = connect.await.err().expect("offline retries must end");
    assert!(crate::client::is_environment_offline_error(&error));
    assert_eq!(started, Some(ready_at));
    let deadline = ready_at + PROVISIONED_ENVIRONMENT_CONNECT_TIMEOUT;
    assert_eq!(Instant::now(), deadline);

    // A second startup attempt shares the original deadline.
    let error = sequence
        .connect_deferred(
            &identity,
            readiness_tx.subscribe(),
            &mut started,
            &mut provisioning_deadline,
        )
        .await
        .err()
        .expect("a retry cannot extend the offline budget");
    assert!(crate::client::is_environment_offline_error(&error));
    assert_eq!(Instant::now(), deadline);
    sequence.assert_requested_identity(&identity, sequence.request_count());
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn provisioned_noise_connection_keeps_other_registry_retry_limits() -> Result<()> {
    let sequence = Arc::new(SequenceNoiseConnectProvider::default());
    for _ in 0..=INITIAL_REGISTRY_MAX_RETRIES {
        sequence.push_error(registry_error(
            http::StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
        ));
    }
    let identity = NoiseChannelIdentity::generate()?;
    let started = tokio::time::Instant::now();

    let error = sequence
        .connect_provisioned(&identity)
        .await
        .err()
        .expect("only an offline executor receives the provisioning grace");

    assert!(matches!(
        error,
        ExecServerError::EnvironmentRegistryHttp {
            status: http::StatusCode::SERVICE_UNAVAILABLE,
            ..
        }
    ));
    assert!(started.elapsed() <= INITIAL_REGISTRY_OPERATION_TIMEOUT);
    assert!(sequence.request_count() <= INITIAL_REGISTRY_MAX_RETRIES as usize + 1);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn provisioned_noise_connection_bounds_a_stalled_retry_request() -> Result<()> {
    let sequence = Arc::new(SequenceNoiseConnectProvider::default());
    sequence.push_error(registry_error(
        http::StatusCode::CONFLICT,
        "environment_offline",
    ));
    for _ in 0..INITIAL_REGISTRY_MAX_RETRIES {
        sequence.push_pending();
    }
    let identity = NoiseChannelIdentity::generate()?;
    let started = tokio::time::Instant::now();
    let error = sequence
        .connect_provisioned(&identity)
        .await
        .err()
        .expect("a stalled registry request must keep the ordinary timeout");

    assert!(matches!(
        error,
        ExecServerError::EnvironmentRegistryRequest(error) if error.is_timeout()
    ));
    assert_eq!(started.elapsed(), INITIAL_REGISTRY_OPERATION_TIMEOUT);
    let requests = sequence.request_count();
    assert!((2..=3).contains(&requests));
    sequence.assert_requested_identity(&identity, requests);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn provisioned_noise_connection_stops_on_a_late_permanent_error() -> Result<()> {
    let sequence = Arc::new(SequenceNoiseConnectProvider::default());
    for _ in 0..10 {
        sequence.push_error(registry_error(
            http::StatusCode::CONFLICT,
            "environment_offline",
        ));
    }
    sequence.push_error(registry_error(http::StatusCode::FORBIDDEN, "forbidden"));
    let identity = NoiseChannelIdentity::generate()?;
    let started = tokio::time::Instant::now();

    let error = sequence
        .connect_provisioned(&identity)
        .await
        .err()
        .expect("a permanent error must stop provisioning retries");

    assert!(matches!(
        error,
        ExecServerError::EnvironmentRegistryHttp {
            status: http::StatusCode::FORBIDDEN,
            code: Some(code),
            ..
        } if code == "forbidden"
    ));
    sequence.assert_requested_identity(&identity, /*requests*/ 11);
    assert!(started.elapsed() > INITIAL_REGISTRY_OPERATION_TIMEOUT);
    Ok(())
}

#[tokio::test]
async fn noise_session_resume_rejects_a_changed_noise_key_before_connecting() -> Result<()> {
    let sequence = Arc::new(SequenceNoiseConnectProvider::default());
    let bundle = test_bundle("ws://must-not-connect.invalid".to_string())?;
    let executor_public_key = NoiseChannelIdentity::generate()?.public_key();
    sequence.push_response(futures::future::ready(Ok(bundle)));
    let strategy = ExecServerReconnectStrategy::NoiseRendezvous {
        executor_public_key,
        provider: sequence,
        identity: NoiseChannelIdentity::generate()?,
        client_name: "test".to_string(),
        connect_timeout: DEFAULT_REMOTE_EXEC_SERVER_CONNECT_TIMEOUT,
        http_client_factory: codex_http_client::HttpClientFactory::new(
            codex_http_client::OutboundProxyPolicy::ReqwestDefault,
        ),
    };
    assert!(
        matches!(strategy.resume("session", &mut "transport").await, Err(ExecServerError::Protocol(message)) if message == "executor key changed during session recovery")
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn noise_session_resume_leaves_registry_retries_to_recovery() -> Result<()> {
    let sequence = Arc::new(SequenceNoiseConnectProvider::default());
    sequence.push_pending();
    sequence.push_error(registry_error(
        http::StatusCode::CONFLICT,
        "environment_offline",
    ));
    let identity = NoiseChannelIdentity::generate()?;
    let strategy = ExecServerReconnectStrategy::NoiseRendezvous {
        executor_public_key: NoiseChannelIdentity::generate()?.public_key(),
        provider: sequence.clone(),
        identity: identity.clone(),
        client_name: "test".to_string(),
        connect_timeout: DEFAULT_REMOTE_EXEC_SERVER_CONNECT_TIMEOUT,
        http_client_factory: codex_http_client::HttpClientFactory::new(
            codex_http_client::OutboundProxyPolicy::ReqwestDefault,
        ),
    };
    let started = tokio::time::Instant::now();
    let mut stage = "transport";
    let error = strategy
        .resume("session", &mut stage)
        .await
        .err()
        .expect("a stalled registry request must time out");
    assert!(matches!(
        &error,
        ExecServerError::EnvironmentRegistryRequest(error) if error.is_timeout()
    ));
    assert!(crate::client::is_retryable_recovery_error(&error));
    assert_eq!(stage, "registry_connect");
    assert_eq!(started.elapsed(), REGISTRY_REQUEST_TIMEOUT);
    sequence.assert_requested_identity(&identity, /*requests*/ 1);

    let started = tokio::time::Instant::now();
    let error = strategy
        .resume("session", &mut "transport")
        .await
        .err()
        .expect("resume must return the offline error");
    assert!(crate::client::is_environment_offline_error(&error));
    assert_eq!(started.elapsed(), std::time::Duration::ZERO);
    sequence.assert_requested_identity(&identity, /*requests*/ 2);
    Ok(())
}

#[tokio::test]
async fn initial_noise_connection_refreshes_bundle_after_exhausting_initial_retries() -> Result<()>
{
    let unauthorized_listener = TcpListener::bind("127.0.0.1:0").await?;
    let unauthorized_url = format!("ws://{}", unauthorized_listener.local_addr()?);
    let unauthorized_server = tokio::spawn(async move {
        let (mut socket, _) = unauthorized_listener.accept().await?;
        let mut request = [0_u8; 4096];
        let _ = socket.read(&mut request).await?;
        socket
            .write_all(
                b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await?;
        socket.shutdown().await?;
        anyhow::Ok(())
    });
    let accepted_listener = TcpListener::bind("127.0.0.1:0").await?;
    let accepted_url = format!("ws://{}", accepted_listener.local_addr()?);
    let executor_identity = NoiseChannelIdentity::generate()?;
    let executor_public_key = executor_identity.public_key();
    let accepted_server = tokio::spawn(async move {
        let (socket, _) = accepted_listener.accept().await?;
        let mut websocket = accept_async(socket).await?;
        let Message::Binary(resume_payload) = websocket.next().await.unwrap()? else {
            anyhow::bail!("expected Noise relay resume frame");
        };
        let resume = decode_relay_message_frame(resume_payload.as_ref())?;
        assert_eq!(resume.validate()?, RelayFrameBodyKind::Resume);
        let Message::Binary(handshake_payload) = websocket.next().await.unwrap()? else {
            anyhow::bail!("expected Noise relay handshake frame");
        };
        let handshake = decode_relay_message_frame(handshake_payload.as_ref())?;
        let stream_id = handshake.stream_id.clone();
        let prologue = noise_channel_prologue("environment", "registration", &stream_id);
        let pending = PendingResponderHandshake::read_request(
            &executor_identity,
            &prologue,
            &handshake.into_handshake_payload()?,
        )?;
        let (_transport, response) = pending.complete()?;
        websocket
            .send(Message::Binary(
                encode_relay_message_frame(&RelayMessageFrame::handshake(stream_id, response))
                    .into(),
            ))
            .await?;
        anyhow::Ok(())
    });
    let sequence = Arc::new(SequenceNoiseConnectProvider::default());
    let unauthorized_bundle = test_bundle(unauthorized_url.clone())?;
    let mut accepted_bundle = test_bundle(accepted_url.clone())?;
    accepted_bundle.executor_public_key = executor_public_key;
    sequence.push_response(async {
        tokio::time::pause();
        Err(registry_error(
            http::StatusCode::CONFLICT,
            "environment_offline",
        ))
    });
    for _ in 1..INITIAL_REGISTRY_MAX_RETRIES {
        sequence.push_error(registry_error(
            http::StatusCode::CONFLICT,
            "environment_offline",
        ));
    }
    sequence.push_response(async move {
        tokio::time::resume();
        Ok(unauthorized_bundle)
    });
    sequence.push_response(async {
        tokio::time::pause();
        Err(registry_error(
            http::StatusCode::CONFLICT,
            "environment_offline",
        ))
    });
    sequence.push_response(async move {
        tokio::time::resume();
        Ok(accepted_bundle)
    });
    let identity = NoiseChannelIdentity::generate()?;

    let _connection = sequence.connect(&identity).await?;

    assert_eq!(
        sequence.returned_urls(),
        vec![unauthorized_url, accepted_url]
    );
    sequence.assert_requested_identity(&identity, INITIAL_REGISTRY_MAX_RETRIES as usize + 3);
    unauthorized_server.await??;
    accepted_server.await??;
    Ok(())
}
