use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::Result;
use bytes::Bytes;
use codex_config::ScopedSkillsConfig;
use futures::future::BoxFuture;
use pretty_assertions::assert_eq;
use test_case::test_case;
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio::sync::oneshot;
use tokio::task::JoinSet;
use tokio_util::task::AbortOnDropHandle;

use super::*;
use crate::EnvironmentConnectionState;
use crate::ExecServerRuntimeOptions;
use crate::NoiseChannelIdentity;
use crate::ProcessId;
use crate::discover_v2::capability_locations::tests as location_fixtures;
use crate::noise_relay::stream_handler::NoiseOutboundMessage;
use crate::noise_relay::stream_handler::NoiseStreamConnection;
use crate::noise_relay::stream_handler::NoiseStreamHandler;
use crate::relay::HarnessKeyValidator;
use crate::relay::run_multiplexed_environment;
use crate::server::ConnectionProcessor;
use codex_http_client::HttpClientFactory;
use codex_http_client::OutboundProxyPolicy;

// These tests exercise real sockets, not keepalive deadlines. The shared unit-test
// Pong timeout is only 100 ms and can expire during Noise handshakes under load.
// A blocking task prevents paused time from auto-advancing while socket I/O is
// pending; dropping the returned sender releases it without polling or sleeping.
fn freeze_clock() -> std::sync::mpsc::Sender<()> {
    tokio::time::pause();
    let (guard, dropped) = std::sync::mpsc::channel();
    tokio::task::spawn_blocking(move || {
        let _ = dropped.recv();
    });
    guard
}

#[derive(Clone)]
struct Target {
    url: String,
    identity: NoiseChannelIdentity,
    registration: String,
}

struct Registry {
    target: Mutex<Target>,
    next_lookup: Mutex<Option<oneshot::Receiver<()>>>,
    lookup_started: Notify,
    offline: AtomicBool,
    calls: AtomicUsize,
}

impl Registry {
    fn block_next_lookup(&self) -> oneshot::Sender<()> {
        let (tx, rx) = oneshot::channel();
        *self.next_lookup.lock().unwrap() = Some(rx);
        tx
    }
}

impl NoiseRendezvousConnectProvider for Registry {
    fn connect_bundle(
        &self,
        _: NoiseChannelPublicKey,
    ) -> BoxFuture<'_, Result<NoiseRendezvousConnectBundle, ExecServerError>> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::Relaxed);
            if self.offline.load(Ordering::Relaxed) {
                return Err(ExecServerError::EnvironmentRegistryHttp {
                    status: http::StatusCode::CONFLICT,
                    code: Some("environment_offline".to_owned()),
                    message: "executor is still starting".to_owned(),
                });
            }
            let target = self.target.lock().unwrap().clone();
            let block = self.next_lookup.lock().unwrap().take();
            if let Some(block) = block {
                self.lookup_started.notify_one();
                block
                    .await
                    .map_err(|_| ExecServerError::Protocol("test lookup failed".to_owned()))?;
            }
            Ok(NoiseRendezvousConnectBundle {
                http_headers: Default::default(),
                websocket_url: target.url,
                environment_id: "environment".to_owned(),
                executor_registration_id: target.registration,
                executor_public_key: target.identity.public_key(),
                harness_key_authorization: "authorization".to_owned(),
            })
        })
    }
}

#[derive(Clone, Default)]
struct Validator {
    handshake: Option<Arc<Notify>>,
    started: Arc<Notify>,
}

impl HarnessKeyValidator for Validator {
    async fn validate_harness_key(
        &self,
        _: &NoiseChannelPublicKey,
        _: &str,
        _: Option<uuid::Uuid>,
    ) -> Result<(), ExecServerError> {
        if let Some(handshake) = &self.handshake {
            self.started.notify_one();
            handshake.notified().await;
        }
        Ok(())
    }
}

#[derive(Clone)]
struct NotifyingProcessor {
    processor: ConnectionProcessor,
    detached: Arc<Notify>,
}

impl NoiseStreamHandler for NotifyingProcessor {
    type Incoming = <ConnectionProcessor as NoiseStreamHandler>::Incoming;
    type Outgoing = <ConnectionProcessor as NoiseStreamHandler>::Outgoing;

    fn decode(payload: Bytes) -> Result<Self::Incoming, ExecServerError> {
        ConnectionProcessor::decode(payload)
    }

    fn encode(mut message: Self::Outgoing) -> Result<NoiseOutboundMessage, ExecServerError> {
        // Advertise the stable contract implemented by this test executor.
        if let crate::rpc::RpcServerOutboundMessage::Response { result, .. } = &mut message
            && let Some(info) = result.get_mut("environmentInfo")
        {
            info["executorVersion"] = serde_json::json!("0.164.0");
        }
        ConnectionProcessor::encode(message)
    }

    async fn run_connection(
        self,
        connection: NoiseStreamConnection<Self::Incoming, Self::Outgoing>,
    ) {
        NoiseStreamHandler::run_connection(self.processor, connection).await;
        // Connection cleanup has detached the session before recovery can resume it.
        self.detached.notify_one();
    }
}

struct Executor {
    target: Target,
    processor: ConnectionProcessor,
    detached: Arc<Notify>,
    _server: AbortOnDropHandle<()>,
}

impl Executor {
    async fn start(validator: Validator) -> Result<Self> {
        Self::start_with_identity(validator, NoiseChannelIdentity::generate()?).await
    }

    async fn start_with_identity(
        validator: Validator,
        identity: NoiseChannelIdentity,
    ) -> Result<Self> {
        let processor = ConnectionProcessor::new(ExecServerRuntimeOptions::new(
            std::env::current_exe()?,
            /*codex_linux_sandbox_exe*/ None,
        )?);
        Self::start_with_processor(validator, identity, processor).await
    }

    async fn start_with_processor(
        validator: Validator,
        identity: NoiseChannelIdentity,
        processor: ConnectionProcessor,
    ) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let target = Target {
            url: format!("ws://{}", listener.local_addr()?),
            identity,
            registration: uuid::Uuid::new_v4().to_string(),
        };
        let executor = target.clone();
        let detached = Arc::new(Notify::new());
        let server_processor = NotifyingProcessor {
            processor: processor.clone(),
            detached: Arc::clone(&detached),
        };
        let server = tokio::spawn(async move {
            let mut connections = JoinSet::new();
            loop {
                tokio::select! {
                    socket = listener.accept() => {
                        let (socket, _) = socket.unwrap();
                        let executor = executor.clone();
                        let processor = server_processor.clone();
                        let validator = validator.clone();
                        connections.spawn(async move {
                            let socket = tokio_tungstenite::accept_async(socket).await.unwrap();
                            run_multiplexed_environment(socket, processor, "environment".to_owned(), executor.registration, executor.identity, validator, /*admission*/ None).await;
                        });
                    }
                    _ = connections.join_next(), if !connections.is_empty() => {}
                }
            }
        });
        Ok(Self {
            target,
            processor,
            detached,
            _server: AbortOnDropHandle::new(server),
        })
    }

    fn client(&self) -> Result<(LazyRemoteExecServerClient, Arc<Registry>)> {
        let registry = Arc::new(Registry {
            target: Mutex::new(self.target.clone()),
            next_lookup: Mutex::new(None),
            lookup_started: Notify::new(),
            offline: AtomicBool::new(false),
            calls: AtomicUsize::new(0),
        });
        let client = LazyRemoteExecServerClient::new(
            ExecServerTransportParams::NoiseRendezvous {
                provider: registry.clone(),
                identity: NoiseChannelIdentity::generate()?,
            },
            HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
        );
        Ok((client, registry))
    }
}

async fn disconnect(client: &ExecServerClient) {
    let rpc_client = {
        let connection = client.inner.connection.lock().unwrap();
        let ConnectionStatus::Connected(rpc_client) = &connection.status else {
            panic!("expected connected session")
        };
        Arc::clone(rpc_client)
    };
    rpc_client.close_transport().await;
}

#[tokio::test]
async fn refresh_cancels_old_recovery_and_connects_without_resuming_old_session() -> Result<()> {
    let _clock = freeze_clock();
    let old = Executor::start(Validator::default()).await?;
    let new = Executor::start(Validator::default()).await?;
    let (client, registry) = old.client()?;
    let original = client.get().await?;
    let process = original
        .register_session(&ProcessId::from("old-process"))
        .await?;
    let blocked_recovery = registry.block_next_lookup();
    disconnect(&original).await;
    registry.lookup_started.notified().await;
    *registry.target.lock().unwrap() = new.target.clone();
    let refresh = client.refresh_connection();
    tokio::pin!(refresh);
    let started = tokio::time::Instant::now();
    assert!(futures::poll!(refresh.as_mut()).is_pending());
    assert!(original.inner.retired.is_cancelled());
    assert!(original.is_disconnected());
    let mut state = client.subscribe_connection_state();
    assert_eq!(
        *state.borrow_and_update(),
        EnvironmentConnectionState::Disconnected
    );
    {
        let mut connection = original.inner.connection.lock().unwrap();
        connection.set_status(ConnectionStatus::Recovering);
        connection.set_status(ConnectionStatus::Failed(
            super::super::ConnectionFailure::Disconnected("late retired failure".to_owned()),
        ));
    }
    assert!(!state.has_changed()?);
    assert_eq!(started.elapsed(), Duration::ZERO);
    refresh.await?;
    let replacement = client.get().await?;
    assert_ne!(original.session_id(), replacement.session_id());
    assert_eq!(
        *client.subscribe_connection_state().borrow(),
        EnvironmentConnectionState::Connected
    );
    assert!(matches!(
        process.write(b"never replay".to_vec()).await,
        Err(ExecServerError::Disconnected(_))
    ));
    // Releasing an old registry response cannot reinstall or disconnect the replacement.
    let _ = blocked_recovery.send(());
    tokio::task::yield_now().await;
    assert!(Arc::ptr_eq(&client.get().await?.inner, &replacement.inner));
    let mut state = client.subscribe_connection_state();
    original
        .inner
        .connection
        .lock()
        .unwrap()
        .set_status(ConnectionStatus::Failed(
            super::super::ConnectionFailure::Disconnected("late old failure".to_owned()),
        ));
    assert!(!state.has_changed()?);
    assert_eq!(
        *state.borrow_and_update(),
        EnvironmentConnectionState::Connected
    );
    assert!(matches!(client.readiness_result(), Some(Ok(()))));
    replacement.environment_status().await?;
    Ok(())
}

#[tokio::test]
async fn refresh_retires_a_still_connected_old_executor() -> Result<()> {
    let _clock = freeze_clock();
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    for name in ["old", "new"] {
        location_fixtures::write(
            &root.join(name),
            &format!("codex/skills/{name}/SKILL.md"),
            &format!("---\nname: {name}\ndescription: {name} executor\n---\n"),
        )?;
    }
    let old = Executor::start(Validator::default()).await?;
    let new = Executor::start(Validator::default()).await?;
    old.processor
        .seed_capability_locations(location_fixtures::request(&root.join("old"))?)
        .await?;
    new.processor
        .seed_capability_locations(location_fixtures::request(&root.join("new"))?)
        .await?;
    let (client, registry) = old.client()?;
    let original = client.get().await?;
    let environment = Arc::new(crate::Environment::remote_with_client(
        client.clone(),
        /*local_runtime_paths*/ None,
        ScopedSkillsConfig::default(),
    ));
    let cache = crate::ExecutorCapabilityDiscoveryV2Cache::default();
    let request = crate::DiscoverV2CapabilitiesRequest {
        force_reload: false,
        cwd: codex_utils_path_uri::PathUri::from_host_native_path(&root)?,
        sandbox: None,
    };
    let inventory = cache
        .discover("environment", &environment, request.clone())
        .await
        .map_err(anyhow::Error::msg)?;
    assert!(inventory.skills.iter().any(|skill| skill.name == "old"));
    environment.refresh_connection().await?;
    let reused = cache
        .discover("environment", &environment, request.clone())
        .await
        .map_err(anyhow::Error::msg)?;
    assert!(Arc::ptr_eq(&inventory, &reused));
    *registry.target.lock().unwrap() = new.target.clone();
    environment.refresh_connection().await?;
    assert!(original.is_disconnected());
    assert_ne!(original.session_id(), client.get().await?.session_id());
    let refreshed = cache
        .discover("environment", &environment, request)
        .await
        .map_err(anyhow::Error::msg)?;
    assert!(!Arc::ptr_eq(&inventory, &refreshed));
    assert!(refreshed.skills.iter().any(|skill| skill.name == "new"));
    assert!(!refreshed.skills.iter().any(|skill| skill.name == "old"));
    Ok(())
}

#[tokio::test]
async fn refresh_preserves_a_current_registration() -> Result<()> {
    let _clock = freeze_clock();
    let executor = Executor::start(Validator::default()).await?;
    let (client, _registry) = executor.client()?;
    let original = client.get().await?;
    let concurrent = client.clone();
    let concurrent = tokio::spawn(async move { concurrent.refresh_connection().await });
    client.refresh_connection().await?;
    concurrent.await??;
    assert!(Arc::ptr_eq(&original.inner, &client.get().await?.inner));
    original.environment_status().await?;
    Ok(())
}

#[tokio::test]
async fn registration_snapshot_changes_only_after_same_key_replacement_is_installed() -> Result<()>
{
    let _clock = freeze_clock();
    let old = Executor::start(Validator::default()).await?;
    let validator = Validator {
        handshake: Some(Arc::new(Notify::new())),
        ..Default::default()
    };
    let new = Executor::start_with_identity(validator.clone(), old.target.identity.clone()).await?;
    let (client, registry) = old.client()?;
    let environment = crate::Environment::remote_with_client(
        client.clone(),
        /*local_runtime_paths*/ None,
        ScopedSkillsConfig::default(),
    );
    assert_eq!(environment.cached_executor_registration_id(), None);
    let original = client.get().await?;
    assert_eq!(
        environment.cached_executor_registration_id(),
        Some(old.target.registration.clone())
    );
    *registry.target.lock().unwrap() = new.target.clone();
    let refreshing = environment.clone();
    let refresh = tokio::spawn(async move { refreshing.refresh_connection().await });
    validator.started.notified().await;
    assert_eq!(
        environment.cached_executor_registration_id(),
        Some(old.target.registration.clone())
    );
    validator.handshake.as_ref().unwrap().notify_one();
    refresh.await??;
    assert_eq!(
        environment.cached_executor_registration_id(),
        Some(new.target.registration.clone())
    );
    assert_ne!(original.session_id(), client.get().await?.session_id());
    assert!(original.is_disconnected());
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn registration_renewal_recovers_the_session_and_running_process() -> Result<()> {
    let _clock = freeze_clock();
    let old = Executor::start(Validator::default()).await?;
    let validator = Validator {
        handshake: Some(Arc::new(Notify::new())),
        ..Default::default()
    };
    let renewed = Executor::start_with_processor(
        validator.clone(),
        old.target.identity.clone(),
        old.processor.clone(),
    )
    .await?;
    let (client, registry) = old.client()?;
    let environment = crate::Environment::remote_with_client(
        client.clone(),
        /*local_runtime_paths*/ None,
        ScopedSkillsConfig::default(),
    );
    let original = client.get().await?;
    let session_id = original.session_id();
    assert_eq!(environment.executor_session_id().await?, session_id);
    let mut params = crate::protocol::ExecParams {
        metadata: Default::default(),
        process_id: ProcessId::from("renewed-process"),
        argv: vec![
            "/bin/sh".to_owned(),
            "-c".to_owned(),
            "IFS= read line; printf 'from-stdin:%s\\n' \"$line\"".to_owned(),
        ],
        cwd: codex_utils_path_uri::PathUri::from_host_native_path(std::env::current_dir()?)?,
        shell_snapshot: None,
        env_policy: None,
        env: Default::default(),
        tty: false,
        pipe_stdin: true,
        arg0: None,
        sandbox: None,
        enforce_managed_network: false,
        managed_network: None,
        network_proxy: None,
    };
    let process = original
        .start_process(params.clone(), crate::ExecStartOptions::default())
        .await?;
    let mut events = process.subscribe_events();
    *registry.target.lock().unwrap() = renewed.target.clone();
    disconnect(&original).await;
    validator.started.notified().await;
    assert_eq!(
        environment.cached_executor_registration_id(),
        Some(old.target.registration.clone())
    );
    old.detached.notified().await;
    // Stop a sibling that's waiting for this same handshake to launch.
    let cancellation = tokio_util::sync::CancellationToken::new();
    let sibling_id = ProcessId::from("cancelled-process");
    params.process_id = sibling_id.clone();
    let backend = environment.get_exec_backend();
    let mut sibling = backend.start_with_options(
        params,
        crate::ExecStartOptions {
            cancel_before_start: Some(cancellation.clone()),
            ..Default::default()
        },
    );
    assert!(futures::poll!(sibling.as_mut()).is_pending());
    cancellation.cancel();
    validator.handshake.as_ref().unwrap().notify_one();
    let sibling = sibling.await;
    assert_eq!(
        original
            .write(&sibling_id, b"probe\n".to_vec(), "probe".to_owned())
            .await?
            .status,
        crate::protocol::WriteStatus::UnknownProcess
    );
    assert!(matches!(sibling, Err(ExecServerError::StartCancelled)));
    original.inner.rpc_client().await?;
    assert_eq!(
        environment.cached_executor_registration_id(),
        Some(renewed.target.registration.clone())
    );
    let recovered = client.get().await?;
    assert!(Arc::ptr_eq(&original.inner, &recovered.inner));
    assert_eq!(recovered.session_id(), session_id);
    assert_eq!(environment.executor_session_id().await?, session_id);
    assert_eq!(
        process.write(b"after-renewal\n".to_vec()).await?.status,
        crate::protocol::WriteStatus::Accepted
    );
    let mut output = Vec::new();
    let mut exit_code = None;
    loop {
        match events.recv().await? {
            crate::process::ExecProcessEvent::Output(chunk) => {
                output.extend_from_slice(&chunk.chunk.into_inner());
            }
            crate::process::ExecProcessEvent::Exited {
                exit_code: code, ..
            } => {
                exit_code = Some(code);
            }
            crate::process::ExecProcessEvent::Closed { .. } => break,
            crate::process::ExecProcessEvent::Failed(message) => {
                anyhow::bail!("process failed after registration renewal: {message}");
            }
        }
    }
    assert_eq!(
        (String::from_utf8(output)?, exit_code),
        ("from-stdin:after-renewal\n".to_owned(), Some(0))
    );
    Ok(())
}

#[tokio::test]
async fn same_key_replacement_cannot_resume_a_missing_session() -> Result<()> {
    let _clock = freeze_clock();
    let old = Executor::start(Validator::default()).await?;
    let replacement =
        Executor::start_with_identity(Validator::default(), old.target.identity.clone()).await?;
    let (client, registry) = old.client()?;
    let environment = crate::Environment::remote_with_client(
        client.clone(),
        /*local_runtime_paths*/ None,
        ScopedSkillsConfig::default(),
    );
    let original = client.get().await?;
    let process = original
        .register_session(&ProcessId::from("old-process"))
        .await?;
    *registry.target.lock().unwrap() = replacement.target.clone();
    disconnect(&original).await;
    assert!(matches!(
        original.inner.rpc_client().await,
        Err(ExecServerError::Disconnected(_))
    ));
    assert_eq!(
        environment.cached_executor_registration_id(),
        Some(old.target.registration.clone())
    );
    assert!(matches!(
        process.write(b"never replay".to_vec()).await,
        Err(ExecServerError::Disconnected(_))
    ));
    assert!(matches!(
        original.environment_status().await,
        Err(ExecServerError::Disconnected(_))
    ));
    Ok(())
}

#[tokio::test]
async fn stale_refresh_lookup_does_not_retire_a_renewed_session() -> Result<()> {
    let _clock = freeze_clock();
    let old = Executor::start(Validator::default()).await?;
    let renewed = Executor::start_with_processor(
        Validator::default(),
        old.target.identity.clone(),
        old.processor.clone(),
    )
    .await?;
    let (client, registry) = old.client()?;
    let environment = crate::Environment::remote_with_client(
        client.clone(),
        /*local_runtime_paths*/ None,
        ScopedSkillsConfig::default(),
    );
    let original = client.get().await?;
    let release = registry.block_next_lookup();
    let refreshing = client.refresh_connection();
    tokio::pin!(refreshing);
    assert!(futures::poll!(refreshing.as_mut()).is_pending());
    *registry.target.lock().unwrap() = renewed.target.clone();
    let recovery = registry.block_next_lookup();
    disconnect(&original).await;
    old.detached.notified().await;
    recovery.send(()).unwrap();
    original.inner.rpc_client().await?;
    assert_eq!(
        environment.cached_executor_registration_id(),
        Some(renewed.target.registration.clone())
    );
    release.send(()).unwrap();
    refreshing.await?;
    assert!(Arc::ptr_eq(&original.inner, &client.get().await?.inner));
    assert!(!original.inner.retired.is_cancelled());
    assert_eq!(
        environment.cached_executor_registration_id(),
        Some(renewed.target.registration.clone())
    );
    original.environment_status().await?;
    Ok(())
}

#[tokio::test]
async fn refresh_cancels_a_stalled_initial_lookup() -> Result<()> {
    let _clock = freeze_clock();
    let old = Executor::start(Validator::default()).await?;
    let new = Executor::start(Validator::default()).await?;
    let (client, registry) = old.client()?;
    let release = registry.block_next_lookup();
    let initial = client.get();
    tokio::pin!(initial);
    assert!(futures::poll!(initial.as_mut()).is_pending());
    *registry.target.lock().unwrap() = new.target.clone();
    client.refresh_connection().await?;
    let mut state = client.subscribe_connection_state();
    assert_eq!(
        *state.borrow_and_update(),
        EnvironmentConnectionState::Connected
    );
    // Finish the cancelled attempt only after its replacement has connected.
    assert!(initial.await.is_err());
    assert!(!state.has_changed()?);
    let _ = release.send(());
    client.get().await?.environment_status().await?;
    Ok(())
}

#[tokio::test]
async fn refresh_cancels_a_stalled_noise_handshake() -> Result<()> {
    let _clock = freeze_clock();
    let validator = Validator {
        handshake: Some(Arc::new(Notify::new())),
        ..Default::default()
    };
    let old = Executor::start(validator.clone()).await?;
    let new = Executor::start(Validator::default()).await?;
    let (client, registry) = old.client()?;
    let connecting = client.clone();
    let initial = tokio::spawn(async move { connecting.get().await });
    validator.started.notified().await;
    *registry.target.lock().unwrap() = new.target.clone();
    client.refresh_connection().await?;
    assert!(initial.await?.is_err());
    validator.handshake.unwrap().notify_one();
    client.get().await?.environment_status().await?;
    assert_eq!(
        *client.subscribe_connection_state().borrow(),
        EnvironmentConnectionState::Connected
    );
    Ok(())
}

#[tokio::test]
async fn failed_refresh_lookup_leaves_the_existing_session_usable() -> Result<()> {
    let _clock = freeze_clock();
    let executor = Executor::start(Validator::default()).await?;
    let (client, registry) = executor.client()?;
    let original = client.get().await?;
    drop(registry.block_next_lookup());
    assert!(client.refresh_connection().await.is_err());
    assert!(Arc::ptr_eq(&original.inner, &client.get().await?.inner));
    original.environment_status().await?;
    Ok(())
}

#[tokio::test]
async fn failed_replacement_connection_keeps_old_handles_retired_and_get_retries() -> Result<()> {
    let _clock = freeze_clock();
    let old = Executor::start(Validator::default()).await?;
    let new = Executor::start(Validator::default()).await?;
    let (client, registry) = old.client()?;
    let original = client.get().await?;
    let process = original
        .register_session(&ProcessId::from("old-process"))
        .await?;

    // The registry knows the replacement, but its endpoint drops the new connection.
    let unavailable = TcpListener::bind("127.0.0.1:0").await?;
    let target = Target {
        url: format!("ws://{}", unavailable.local_addr()?),
        ..new.target.clone()
    };
    let _rejected_connection = AbortOnDropHandle::new(tokio::spawn(async move {
        drop(unavailable.accept().await.unwrap());
    }));
    *registry.target.lock().unwrap() = target;
    // The refresh now exhausts the transport retry window. Resume time to let it expire,
    // then freeze it again for the following Noise handshake.
    tokio::time::resume();
    let refresh = client.refresh_connection().await;
    tokio::time::pause();
    assert!(matches!(
        refresh,
        Err(ExecServerError::ConnectionAttempt(_))
    ));
    assert!(original.inner.retired.is_cancelled());
    assert!(matches!(
        original.environment_status().await,
        Err(ExecServerError::Disconnected(_))
    ));
    assert!(matches!(
        process.write(b"never replay".to_vec()).await,
        Err(ExecServerError::Disconnected(_))
    ));
    assert_eq!(
        *client.subscribe_connection_state().borrow(),
        EnvironmentConnectionState::Disconnected
    );

    // A later caller retries against the registry instead of reviving the retired client.
    *registry.target.lock().unwrap() = new.target.clone();
    let replacement = client.get().await?;
    assert_ne!(original.session_id(), replacement.session_id());
    replacement.environment_status().await?;
    assert_eq!(
        *client.subscribe_connection_state().borrow(),
        EnvironmentConnectionState::Connected
    );
    assert!(matches!(
        process.write(b"still retired".to_vec()).await,
        Err(ExecServerError::Disconnected(_))
    ));
    Ok(())
}

#[tokio::test]
async fn superseded_refresh_lookup_does_not_retire_a_newer_session() -> Result<()> {
    let _clock = freeze_clock();
    let old = Executor::start(Validator::default()).await?;
    let new = Executor::start(Validator::default()).await?;
    let (client, registry) = old.client()?;
    let original = client.get().await?;
    let release = registry.block_next_lookup();
    let refreshing = client.refresh_connection();
    tokio::pin!(refreshing);
    assert!(futures::poll!(refreshing.as_mut()).is_pending());
    *registry.target.lock().unwrap() = new.target.clone();
    original.inner.retire(EXECUTOR_REPLACED).await;
    let replacement = client.get().await?;
    release.send(()).unwrap();
    refreshing.await?;
    assert!(Arc::ptr_eq(&replacement.inner, &client.get().await?.inner));
    assert!(!replacement.inner.retired.is_cancelled());
    replacement.environment_status().await?;
    Ok(())
}

#[tokio::test]
async fn provisioned_environment_waits_for_offline_executor_on_the_same_handle() -> Result<()> {
    let _clock = freeze_clock();
    let executor = Executor::start(Validator::default()).await?;
    let (_, registry) = executor.client()?;
    registry.offline.store(true, Ordering::Relaxed);
    let manager = crate::EnvironmentManager::from_snapshot(
        crate::environment_provider::EnvironmentProviderSnapshot {
            environments: Vec::new(),
            default: crate::environment_provider::EnvironmentDefault::Disabled,
            include_local: false,
        },
        /*local_runtime_paths*/ None,
        HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
    )?;
    let environment = manager
        .report_environment_provisioning_status(
            "environment".to_owned(),
            Ok(crate::EnvironmentReadyInfo::default()),
            registry.clone(),
        )?
        .expect("provisioned environment");
    let ready = environment.wait_until_ready();
    let info = environment.info();
    tokio::pin!(ready, info);
    assert!(futures::poll!(ready.as_mut()).is_pending());
    assert!(futures::poll!(info.as_mut()).is_pending());
    assert_eq!(registry.calls.load(Ordering::Relaxed), 1);

    // A restore can outlast both the ordinary registry retry count and deadline.
    for _ in 0..35 {
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(futures::poll!(ready.as_mut()).is_pending());
        assert!(futures::poll!(info.as_mut()).is_pending());
    }
    assert!(registry.calls.load(Ordering::Relaxed) > 5);
    let reported = manager
        .report_environment_provisioning_status(
            "environment".to_owned(),
            Ok(crate::EnvironmentReadyInfo::default()),
            registry.clone(),
        )?
        .expect("same provisioned environment");
    assert!(Arc::ptr_eq(&environment, &reported));
    assert!(futures::poll!(ready.as_mut()).is_pending());
    assert!(futures::poll!(info.as_mut()).is_pending());

    registry.offline.store(false, Ordering::Relaxed);
    tokio::time::advance(Duration::from_secs(8)).await;
    let ((), _) = tokio::try_join!(ready, info)?;
    assert_eq!(
        environment.cached_executor_registration_id(),
        Some(executor.target.registration.clone())
    );
    Ok(())
}

#[tokio::test]
async fn retirement_closes_only_the_selected_environment_connection() -> Result<()> {
    let _clock = freeze_clock();
    let executor = Executor::start(Validator::default()).await?;
    let (_, registry) = executor.client()?;
    let (other, _) = executor.client()?;
    let other = other.get().await?;
    let manager = crate::EnvironmentManager::from_snapshot(
        crate::environment_provider::EnvironmentProviderSnapshot {
            environments: Vec::new(),
            default: crate::environment_provider::EnvironmentDefault::Disabled,
            include_local: false,
        },
        /*local_runtime_paths*/ None,
        HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
    )?;
    let environment = manager
        .materialize_pending_noise_environment("environment".to_owned(), registry.clone())?;
    manager.report_environment_provisioning_status(
        "environment".to_owned(),
        Ok(crate::EnvironmentReadyInfo::default()),
        registry.clone(),
    )?;
    environment.info().await?;
    let calls_before = registry.calls.load(Ordering::Relaxed);

    tokio::try_join!(
        environment.retire_connection(),
        environment.retire_connection()
    )?;
    executor.detached.notified().await;

    let state = environment.subscribe_connection_state().unwrap();
    assert_eq!(*state.borrow(), EnvironmentConnectionState::Disconnected);
    assert!(matches!(
        environment.info().await,
        Err(ExecServerError::Disconnected(_))
    ));
    assert!(matches!(
        environment.refresh_connection().await,
        Err(ExecServerError::Disconnected(_))
    ));
    assert_eq!(registry.calls.load(Ordering::Relaxed), calls_before);
    other.environment_status().await?;
    Ok(())
}

#[tokio::test]
async fn retirement_cancels_startup_and_explicit_refresh() -> Result<()> {
    let _clock = freeze_clock();
    let executor = Executor::start(Validator::default()).await?;
    let (client, registry) = executor.client()?;
    let startup_lookup = registry.block_next_lookup();
    let startup = tokio::spawn({
        let client = client.clone();
        async move { client.wait_until_ready().await }
    });
    registry.lookup_started.notified().await;

    let refresh_lookup = registry.block_next_lookup();
    let refresh = tokio::spawn({
        let client = client.clone();
        async move { client.refresh_connection().await }
    });
    registry.lookup_started.notified().await;
    client.retire_connection().await?;

    assert!(matches!(
        startup.await?,
        Err(ExecServerError::Disconnected(_))
    ));
    assert!(matches!(
        refresh.await?,
        Err(ExecServerError::Disconnected(_))
    ));
    assert!(startup_lookup.send(()).is_err());
    assert!(refresh_lookup.send(()).is_err());
    assert!(client.startup_finished());
    assert!(matches!(
        client.get().await,
        Err(ExecServerError::Disconnected(_))
    ));
    assert_eq!(registry.calls.load(Ordering::Relaxed), 2);
    Ok(())
}

#[tokio::test]
async fn repeated_ready_preserves_policy_and_mcp_inputs_without_extending_policy_ttl() -> Result<()>
{
    let _clock = freeze_clock();
    let executor = Executor::start(Validator::default()).await?;
    let (_, registry) = executor.client()?;
    let manager = crate::EnvironmentManager::default_for_tests();
    let report_ready = || {
        manager.report_environment_provisioning_status(
            "environment".to_owned(),
            Ok(crate::EnvironmentReadyInfo::default()),
            registry.clone(),
        )
    };
    let environment = report_ready()?.expect("provisioned environment");
    let info = environment.info().await?;
    let cwd = codex_utils_path_uri::PathUri::parse("file:///workspace")?;
    let ttl = Duration::from_millis(/*millis*/ 10);
    let log = tempfile::NamedTempFile::new()?;
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(Mutex::new(log.reopen()?))
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let read = || {
        environment.read_policy_inputs(&cwd, || ttl, /*max_age*/ None, async {
            // Ready can arrive while the executor read is still in flight.
            report_ready()?;
            let config = serde_json::from_value(serde_json::json!({
                "codexHomeDir": "file:///codex-home",
                "config": {"cloudInsertionIndex": 0, "layers": []},
                "requirements": {"cloudInsertionIndex": 0, "layers": []}
            }))?;
            Ok::<_, anyhow::Error>((config, info.clone()))
        })
    };
    let initial = read().await?;
    assert!(Arc::ptr_eq(&initial, &read().await?));

    tokio::time::advance(ttl / 2).await;
    report_ready()?;
    let mcp = environment
        .cached_mcp_inputs(&cwd)
        .expect("cached MCP inputs");
    assert!(Arc::ptr_eq(&initial, &mcp));
    assert!(Arc::ptr_eq(&initial, &read().await?));

    tokio::time::advance(ttl / 2).await;
    let refreshed = read().await?;
    assert!(!Arc::ptr_eq(&initial, &refreshed));

    environment.invalidate_mcp_inputs(tokio::time::Instant::now());
    assert_eq!(
        environment.cached_mcp_inputs(&cwd).err(),
        Some("mcp_config_reloaded")
    );
    assert!(Arc::ptr_eq(&refreshed, &read().await?));

    let output = std::fs::read_to_string(log.path())?;
    let misses = output
        .lines()
        .filter(|line| line.contains("codex.exec_server.config_cache_miss"))
        .collect::<Vec<_>>();
    assert_eq!(misses.len(), 2);
    assert!(misses[0].contains(r#"cache="policy" reason="empty""#));
    assert!(misses[1].contains(r#"cache="policy" reason="ttl_expired""#));
    Ok(())
}

#[tokio::test]
async fn environment_refresh_preserves_environment_and_filesystem_handles() -> Result<()> {
    let _clock = freeze_clock();
    let old = Executor::start(Validator::default()).await?;
    let new = Executor::start(Validator::default()).await?;
    let (_, registry) = old.client()?;
    let manager = crate::EnvironmentManager::from_snapshot(
        crate::environment_provider::EnvironmentProviderSnapshot {
            environments: Vec::new(),
            default: crate::environment_provider::EnvironmentDefault::Disabled,
            include_local: false,
        },
        /*local_runtime_paths*/ None,
        HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
    )?;
    let environment = manager
        .materialize_pending_noise_environment("environment".to_owned(), registry.clone())?;
    manager.report_environment_provisioning_status(
        "environment".to_owned(),
        Ok(crate::EnvironmentReadyInfo {
            selected_capability_roots: Vec::new(),
        }),
        registry.clone(),
    )?;
    environment.info().await?;
    let filesystem = environment.get_filesystem();
    *registry.target.lock().unwrap() = new.target.clone();
    environment.refresh_connection().await?;
    assert!(Arc::ptr_eq(
        &environment,
        &manager.get_environment("environment").unwrap()
    ));
    assert!(Arc::ptr_eq(&filesystem, &environment.get_filesystem()));
    environment.info().await?;
    Ok(())
}

#[tokio::test]
async fn refresh_does_not_accept_cached_metadata_during_recovery() -> Result<()> {
    let _clock = freeze_clock();
    let executor = Executor::start(Validator::default()).await?;
    let (client, registry) = executor.client()?;
    let original = client.get().await?;
    original.environment_info().await?;
    let blocked_recovery = registry.block_next_lookup();
    disconnect(&original).await;
    registry.lookup_started.notified().await;
    let started = tokio::time::Instant::now();
    assert!(matches!(
        client.refresh_connection().await,
        Err(ExecServerError::Disconnected(_))
    ));
    assert_eq!(started.elapsed(), Duration::ZERO);
    assert!(!original.inner.retired.is_cancelled());
    drop(blocked_recovery);
    Ok(())
}

#[tokio::test]
async fn refresh_before_startup_marks_startup_finished() -> Result<()> {
    let _clock = freeze_clock();
    let executor = Executor::start(Validator::default()).await?;
    let (client, _) = executor.client()?;
    assert!(!client.startup_finished());
    client.refresh_connection().await?;
    assert!(client.startup_finished());
    assert!(matches!(client.readiness_result(), Some(Ok(()))));
    Ok(())
}

struct ControlledRpc {
    client: ExecServerClient,
    requests: tokio::sync::mpsc::Receiver<codex_exec_server_protocol::JSONRPCMessage>,
    responses: tokio::sync::mpsc::Sender<crate::connection::JsonRpcConnectionEvent>,
}

fn controlled_connection() -> (
    crate::connection::JsonRpcConnection,
    tokio::sync::mpsc::Receiver<codex_exec_server_protocol::JSONRPCMessage>,
    tokio::sync::mpsc::Sender<crate::connection::JsonRpcConnectionEvent>,
) {
    use crate::connection::JsonRpcConnection;
    use crate::connection::JsonRpcTransport;
    let (outgoing_tx, requests) = tokio::sync::mpsc::channel(/*buffer*/ 8);
    let (responses, incoming_rx) = tokio::sync::mpsc::channel(/*buffer*/ 8);
    let connection = JsonRpcConnection {
        outgoing_tx,
        incoming_rx,
        disconnected_rx: tokio::sync::watch::channel(/*init*/ false).1,
        task_handles: Vec::new(),
        transport: JsonRpcTransport::Plain,
    };
    (connection, requests, responses)
}

async fn controlled_rpc() -> Result<ControlledRpc> {
    use crate::connection::JsonRpcConnectionEvent;
    use codex_exec_server_protocol::JSONRPCMessage;
    use codex_exec_server_protocol::JSONRPCResponse;
    let (connection, mut requests, responses) = controlled_connection();
    let connecting = ExecServerClient::connect(connection, /*options*/ Default::default());
    tokio::pin!(connecting);
    assert!(futures::poll!(connecting.as_mut()).is_pending());
    let Some(JSONRPCMessage::Request(initialize)) = requests.recv().await else {
        anyhow::bail!("expected initialize request");
    };
    responses
        .send(JsonRpcConnectionEvent::message(JSONRPCMessage::Response(
            JSONRPCResponse {
                id: initialize.id,
                result: serde_json::json!({"sessionId": "controlled-session"}),
            },
        )))
        .await?;
    let client = connecting.await?;
    assert!(matches!(
        requests.recv().await,
        Some(JSONRPCMessage::Notification(_))
    ));
    Ok(ControlledRpc {
        client,
        requests,
        responses,
    })
}

#[tokio::test]
async fn checked_binary_file_reads_follow_the_resumed_transport() -> Result<()> {
    use crate::client::NoiseInitializeContext;
    use crate::connection::JsonRpcConnectionEvent;
    use crate::protocol::EnvironmentInfo;
    use crate::rpc::RpcClient;
    use codex_exec_server_protocol::JSONRPCMessage;
    use codex_exec_server_protocol::JSONRPCResponse;

    let original = controlled_rpc().await?;
    // Environment info outlives an individual connection. A cached or echoed
    // capability in that object must never enable frames on a new transport.
    let mut info = serde_json::to_value(EnvironmentInfo::local())?;
    info["capabilities"]["checkedBinaryFileRead"] = true.into();
    let cached: EnvironmentInfo = serde_json::from_value(info.clone())?;
    original
        .client
        .inner
        .environment_info
        .set(Arc::new(cached))
        .expect("seed legacy metadata");
    let metadata = original.client.environment_info().await?;
    assert!(
        serde_json::to_value(metadata.as_ref())?["capabilities"]
            .get("checkedBinaryFileRead")
            .is_none()
    );

    for (use_noise, mut result, expected) in [
        (
            true,
            serde_json::json!({"checkedBinaryFileRead": true}),
            true,
        ),
        // An earlier binary reader could silently ignore the config check.
        (true, serde_json::json!({"binaryFileRead": true}), false),
        (true, serde_json::json!({"environmentInfo": info}), false),
        (
            false,
            serde_json::json!({"checkedBinaryFileRead": true}),
            false,
        ),
    ] {
        result["sessionId"] = "controlled-session".into();
        let (connection, mut requests, responses) = controlled_connection();
        let (rpc, _events) = RpcClient::new(connection);
        let options = crate::client_api::ExecServerClientConnectOptions {
            resume_session_id: Some("controlled-session".to_owned()),
            ..Default::default()
        };
        let context = use_noise.then(|| NoiseInitializeContext {
            executor_registration_id: "registration".to_owned(),
            span: tracing::Span::none(),
            timeout_for_error: options.initialize_timeout,
        });
        let init = original
            .client
            .initialize_rpc(&rpc, options, context, /*registry_retry_attempt*/ None);
        tokio::pin!(init);
        assert!(futures::poll!(init.as_mut()).is_pending());
        let Some(JSONRPCMessage::Request(request)) = requests.recv().await else {
            anyhow::bail!("expected initialize request");
        };
        responses
            .send(JsonRpcConnectionEvent::message(JSONRPCMessage::Response(
                JSONRPCResponse {
                    id: request.id,
                    result,
                },
            )))
            .await?;
        init.await?;
        assert_eq!(
            rpc.checked_binary_file_read.load(Ordering::Acquire),
            expected
        );
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum BusyResume {
    Detach,
    StayAttached,
    DisconnectDuringBackoff,
}

#[test_case(Some(1), Duration::from_secs(10), BusyResume::Detach; "reuses one transport across busy responses")]
#[test_case(Some(1), Duration::from_millis(100), BusyResume::StayAttached; "hands back to recovery if backoff exceeds budget")]
#[test_case(None, Duration::from_secs(10), BusyResume::StayAttached; "explicit resume does not wait on a live owner")]
#[test_case(Some(1), Duration::from_secs(10), BusyResume::DisconnectDuringBackoff; "reconnects after one delay if the socket closes during backoff")]
#[tokio::test(start_paused = true)]
async fn busy_noise_resume(
    mut retries: Option<u32>,
    initialize_timeout: Duration,
    scenario: BusyResume,
) -> Result<()> {
    use crate::client::NoiseInitializeContext;
    use crate::client::recovery::reconnect_immediately;
    use crate::connection::JsonRpcConnectionEvent;
    use crate::rpc::RpcClient;
    use codex_exec_server_protocol::JSONRPCError;
    use codex_exec_server_protocol::JSONRPCMessage;
    use codex_exec_server_protocol::JSONRPCResponse;
    let original = controlled_rpc().await?;
    let (connection, mut requests, responses) = controlled_connection();
    let (rpc, _events) = RpcClient::new(connection);
    let server = tokio::spawn(async move {
        let mut ids = Vec::new();
        let expected_requests = match scenario {
            BusyResume::Detach => 3,
            BusyResume::StayAttached | BusyResume::DisconnectDuringBackoff => 1,
        };
        for attempt in 0..expected_requests {
            let Some(JSONRPCMessage::Request(request)) = requests.recv().await else {
                anyhow::bail!("expected resume request on the same connection");
            };
            assert_eq!(request.method, "initialize");
            assert_eq!(
                request.params.unwrap()["resumeSessionId"],
                "controlled-session"
            );
            assert!(!ids.contains(&request.id));
            ids.push(request.id.clone());
            let reply = if attempt < 2 {
                JSONRPCMessage::Error(JSONRPCError {
                    id: request.id,
                    error: crate::rpc::session_already_attached("busy".to_owned()),
                })
            } else {
                JSONRPCMessage::Response(JSONRPCResponse {
                    id: request.id,
                    result: serde_json::json!({"sessionId": "controlled-session"}),
                })
            };
            responses
                .send(JsonRpcConnectionEvent::message(reply))
                .await?;
        }
        if matches!(scenario, BusyResume::DisconnectDuringBackoff) {
            // Let the client receive the refusal and enter its backoff first.
            tokio::time::sleep(Duration::from_millis(100)).await;
            responses
                .send(JsonRpcConnectionEvent::Disconnected { reason: None })
                .await?;
        }
        anyhow::Ok((requests, responses))
    });
    let started = Instant::now();
    let before = retries;
    let result = original
        .client
        .initialize_rpc(
            &rpc,
            crate::client_api::ExecServerClientConnectOptions {
                initialize_timeout,
                resume_session_id: Some("controlled-session".to_owned()),
                ..Default::default()
            },
            Some(NoiseInitializeContext {
                executor_registration_id: "registration".to_owned(),
                span: tracing::Span::none(),
                timeout_for_error: initialize_timeout,
            }),
            retries.as_mut(),
        )
        .await;
    // A missing retry should close the request stream instead of hanging the server.
    drop(rpc);
    let (mut requests, _responses) = server.await??;
    match scenario {
        BusyResume::DisconnectDuringBackoff => {
            let error = result.expect_err("socket closed during the busy delay");
            let before = before.expect("automatic resume has a retry counter");
            let after = retries.expect("automatic resume has a retry counter");
            assert_eq!(after, before + 1);
            assert_eq!(
                started.elapsed(),
                registry_recovery_retry_delay("controlled-session", before)
            );
            assert!(reconnect_immediately(&error, before, after));
            assert!(!reconnect_immediately(&error, before, before));
        }
        BusyResume::StayAttached => {
            assert!(matches!(
                result,
                Err(ExecServerError::Server {
                    code: crate::rpc::SESSION_ALREADY_ATTACHED_ERROR_CODE,
                    ..
                })
            ));
            assert_eq!(retries, before);
        }
        BusyResume::Detach => {
            result?;
            assert_eq!(retries, Some(3));
            assert!(started.elapsed() >= Duration::from_secs(3));
            assert!(matches!(
                requests.try_recv(),
                Ok(JSONRPCMessage::Notification(n)) if n.method == "initialized"
            ));
        }
    }
    assert!(requests.is_empty());
    Ok(())
}

#[derive(Clone, Copy)]
enum QueuedRead {
    RetireBeforeOpen,
    RetireBeforeData,
    RetireBeforeEof,
    Disconnect,
}

#[test_case(QueuedRead::RetireBeforeOpen; "before open")]
#[test_case(QueuedRead::RetireBeforeData; "before data")]
#[test_case(QueuedRead::RetireBeforeEof; "before eof")]
#[test_case(QueuedRead::Disconnect; "ordinary disconnect")]
#[tokio::test]
async fn queued_binary_read_on_executor_replacement(scenario: QueuedRead) -> Result<()> {
    use crate::FileSystemSandboxContext;
    use crate::connection::JsonRpcConnectionEvent;
    use crate::rpc::binary_response::BinaryFrame;
    use codex_exec_server_protocol::JSONRPCMessage;
    use codex_exec_server_protocol::JSONRPCResponse;
    use codex_exec_server_protocol::RequestId;
    use codex_protocol::models::PermissionProfile;
    use futures::TryStreamExt;

    let mut rpc = controlled_rpc().await?;
    let transport = rpc.client.rpc_client_without_recovery()?;
    transport
        .checked_binary_file_read
        .store(true, Ordering::Release);
    let path = "file:///queued".parse()?;
    let sandbox = FileSystemSandboxContext::from_permission_profile(
        PermissionProfile::read_only(),
        "file:///".parse()?,
    );
    let open = rpc.client.fs_read_file_stream(&path, &sandbox);
    tokio::pin!(open);
    assert!(futures::poll!(open.as_mut()).is_pending());
    let Some(JSONRPCMessage::Request(request)) = rpc.requests.recv().await else {
        anyhow::bail!("expected file read");
    };
    let RequestId::Integer(id) = request.id else {
        anyhow::bail!("expected numeric request id");
    };
    let data = Bytes::from_static(b"queued");
    rpc.responses
        .send(JsonRpcConnectionEvent::Binary(BinaryFrame {
            id,
            content_length: Some(data.len() as u64),
            data: data.clone(),
        }))
        .await?;
    rpc.responses
        .send(JsonRpcConnectionEvent::message(JSONRPCMessage::Response(
            JSONRPCResponse {
                id: request.id,
                result: serde_json::Value::Null,
            },
        )))
        .await?;
    // The reader has received both frames and removed the pending request.
    tokio::time::timeout(Duration::from_secs(5), async {
        while transport.pending_request_count().await != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    if matches!(scenario, QueuedRead::Disconnect) {
        transport.close_transport().await;
        let mut stream = open.await?.expect("streaming enabled").stream;
        assert_eq!(stream.try_next().await?, Some(data));
        assert_eq!(stream.try_next().await?, None);
    } else if matches!(scenario, QueuedRead::RetireBeforeOpen) {
        rpc.client.inner.retire(EXECUTOR_REPLACED).await;
        assert!(matches!(open.await, Err(ExecServerError::Disconnected(_))));
    } else {
        let mut stream = open.await?.expect("streaming enabled").stream;
        if matches!(scenario, QueuedRead::RetireBeforeEof) {
            assert_eq!(stream.try_next().await?, Some(data));
        }
        rpc.client.inner.retire(EXECUTOR_REPLACED).await;
        let error = stream.try_next().await.expect_err("executor replaced");
        assert_eq!(error.kind(), std::io::ErrorKind::ConnectionAborted);
    }
    Ok(())
}

#[tokio::test]
#[expect(
    clippy::await_holding_invalid_type,
    reason = "hold stream cleanup pending to exercise retirement ordering"
)]
async fn retirement_rejects_pending_mutation_before_stream_cleanup() -> Result<()> {
    use crate::connection::JsonRpcConnectionEvent;
    use codex_exec_server_protocol::JSONRPCMessage;
    use codex_exec_server_protocol::JSONRPCResponse;
    for response_queued in [false, true] {
        let mut rpc = controlled_rpc().await?;
        let call = rpc.client.fs_remove(crate::protocol::FsRemoveParams {
            path: "file:///retired-file".parse()?,
            recursive: None,
            force: None,
            follow_symlinks: None,
            sandbox: None,
        });
        tokio::pin!(call);
        assert!(futures::poll!(call.as_mut()).is_pending());
        let Some(JSONRPCMessage::Request(request)) = rpc.requests.recv().await else {
            anyhow::bail!("expected filesystem request");
        };
        let response = JSONRPCMessage::Response(JSONRPCResponse {
            id: request.id,
            result: serde_json::json!({}),
        });
        if response_queued {
            rpc.responses
                .send(JsonRpcConnectionEvent::message(response.clone()))
                .await?;
            let transport = rpc.client.rpc_client_without_recovery()?;
            tokio::time::timeout(Duration::from_secs(5), async {
                while transport.pending_request_count().await != 0 {
                    tokio::task::yield_now().await;
                }
            })
            .await?;
        }
        // Hold stream cleanup. Cover both a late response and one already queued
        // for the caller when retirement begins; closing the socket alone misses the latter.
        let streams = rpc.client.inner.http_body_streams_write_lock.lock().await;
        let retirement = rpc.client.inner.retire(EXECUTOR_REPLACED);
        tokio::pin!(retirement);
        assert!(futures::poll!(retirement.as_mut()).is_pending());
        if !response_queued {
            rpc.responses
                .send(JsonRpcConnectionEvent::message(response))
                .await?;
        }
        assert!(matches!(call.await, Err(ExecServerError::Disconnected(_))));
        drop(streams);
        retirement.await;
    }
    Ok(())
}

#[tokio::test]
#[expect(
    clippy::await_holding_invalid_type,
    reason = "hold stream cleanup pending to exercise retirement ordering"
)]
async fn retirement_rejects_pending_process_start_before_stream_cleanup() -> Result<()> {
    use crate::connection::JsonRpcConnectionEvent;
    use codex_exec_server_protocol::JSONRPCMessage;
    use codex_exec_server_protocol::JSONRPCResponse;
    for response_queued in [false, true] {
        let mut rpc = controlled_rpc().await?;
        let process_id = ProcessId::from("retired-process");
        let call = rpc.client.start_process(
            crate::protocol::ExecParams {
                metadata: Default::default(),
                process_id: process_id.clone(),
                argv: vec!["unused".to_owned()],
                cwd: "file:///".parse()?,
                shell_snapshot: None,
                env_policy: None,
                env: Default::default(),
                tty: false,
                pipe_stdin: false,
                arg0: None,
                sandbox: None,
                enforce_managed_network: false,
                managed_network: None,
                network_proxy: None,
            },
            crate::ExecStartOptions::default(),
        );
        tokio::pin!(call);
        assert!(futures::poll!(call.as_mut()).is_pending());
        let Some(JSONRPCMessage::Request(request)) = rpc.requests.recv().await else {
            anyhow::bail!("expected process start request");
        };
        let response = JSONRPCMessage::Response(JSONRPCResponse {
            id: request.id,
            result: serde_json::json!({"processId": "retired-process"}),
        });
        if response_queued {
            rpc.responses
                .send(JsonRpcConnectionEvent::message(response.clone()))
                .await?;
            let state = rpc
                .client
                .inner
                .get_session(&process_id)
                .expect("pending process");
            // The start task has a second response channel to the original caller.
            tokio::time::timeout(Duration::from_secs(5), async {
                while !state.recoverable.load(std::sync::atomic::Ordering::Acquire) {
                    tokio::task::yield_now().await;
                }
            })
            .await?;
        }
        let streams = rpc.client.inner.http_body_streams_write_lock.lock().await;
        let retirement = rpc.client.inner.retire(EXECUTOR_REPLACED);
        tokio::pin!(retirement);
        assert!(futures::poll!(retirement.as_mut()).is_pending());
        if !response_queued {
            rpc.responses
                .send(JsonRpcConnectionEvent::message(response))
                .await?;
        }
        assert!(matches!(call.await, Err(ExecServerError::Disconnected(_))));
        drop(streams);
        retirement.await;
    }
    Ok(())
}

#[tokio::test]
async fn application_policy_registry_denial_does_not_poison_later_noise_startup() -> Result<()> {
    let _clock = freeze_clock();
    let executor = Executor::start(Validator::default()).await?;
    let registry = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path(
            "/cloud/environment/environment/connect",
        ))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "environment_id": "environment",
                "url": executor.target.url,
                "security_profile": "noise_hybrid_ik_v1",
                "executor_registration_id": executor.target.registration,
                "executor_public_key": executor.target.identity.public_key(),
                "harness_key_authorization": "authorization",
            })),
        )
        .expect(1)
        .mount(&registry)
        .await;
    let controller = codex_http_client::NetworkPolicyController::default();
    let policy = controller.policy();
    let factory = HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault)
        .with_network_policy(policy.clone());
    let provider = crate::remote::NoiseRendezvousEnvironmentConfig::new(
        registry.uri(),
        "environment".into(),
        "registry-token".into(),
        /*chatgpt_account_id*/ None,
    )?
    .into_connect_provider(factory.clone())?;
    let client = LazyRemoteExecServerClient::new(
        ExecServerTransportParams::NoiseRendezvous {
            provider,
            identity: NoiseChannelIdentity::generate()?,
        },
        factory,
    );
    let error = client.get().await.err().unwrap();
    assert_eq!(
        error.application_network_policy_denial(),
        Some(codex_http_client::NetworkPolicyDenied::Unavailable)
    );
    assert!(!crate::client::is_retryable_recovery_error(&error));
    assert!(registry.received_requests().await.unwrap().is_empty());
    controller.publish(
        policy.revision(),
        codex_http_client::DestinationPolicy::Unrestricted,
    );
    client.get().await?;
    Ok(())
}

/// A closed transport is recovery, even before the recovery task changes session status.
#[tokio::test]
async fn connection_watch_reports_recovery_before_recovery_task_runs() -> Result<()> {
    let _clock = freeze_clock();
    let executor = Executor::start(Validator::default()).await?;
    let (client, registry) = executor.client()?;
    let original = client.get().await?;
    let mut state = client.subscribe_connection_state();
    let release = registry.block_next_lookup();
    // Closing does not yield, so publishing here precedes the RPC reader's recovery task.
    disconnect(&original).await;
    assert!(matches!(
        original.inner.connection.lock().unwrap().status,
        ConnectionStatus::Connected(_)
    ));
    original.attach_environment_connection_state(client.environment_connection_state_tx.clone());
    assert_eq!(
        *state.borrow_and_update(),
        EnvironmentConnectionState::Recovering
    );
    assert!(client.fail_fast().get().await.is_err());

    registry.lookup_started.notified().await;
    executor.detached.notified().await;
    assert_eq!(
        *state.borrow_and_update(),
        EnvironmentConnectionState::Recovering
    );
    let waiting = original.inner.rpc_client();
    tokio::pin!(waiting);
    assert!(futures::poll!(waiting.as_mut()).is_pending());
    release.send(()).unwrap();
    waiting.await?;
    assert!(state.has_changed()?);
    assert_eq!(
        *state.borrow_and_update(),
        EnvironmentConnectionState::Connected
    );
    assert!(!state.has_changed()?);
    original.environment_status().await?;
    Ok(())
}

/// Refresh announces retirement before asynchronous transport cleanup. A delayed
/// callback from that transport must not leave the shared watch in Recovering.
#[tokio::test]
async fn late_recovery_callback_cannot_overwrite_retirement() -> Result<()> {
    let _clock = freeze_clock();
    let executor = Executor::start(Validator::default()).await?;
    let (client, _registry) = executor.client()?;
    let original = client.get().await?;
    let mut state = client.subscribe_connection_state();
    let rpc = {
        let current = client.current_client.lock().unwrap();
        let connection = current.as_ref().unwrap().inner.connection.lock().unwrap();
        let ConnectionStatus::Connected(rpc) = &connection.status else {
            panic!("expected connected session");
        };
        // Stop at refresh's retirement/publication boundary.
        original.inner.retired.cancel();
        client
            .environment_connection_state_tx
            .send_replace(EnvironmentConnectionState::Disconnected);
        Arc::clone(rpc)
    };
    original
        .inner
        .request_recovery(rpc, "late old transport callback".to_owned());
    original.inner.retire(EXECUTOR_REPLACED).await;
    // A failed replacement adds no further wakeup in the base implementation.
    assert_eq!(
        *state.borrow_and_update(),
        EnvironmentConnectionState::Disconnected
    );
    Ok(())
}

#[tokio::test]
async fn approved_file_read_never_crosses_a_reconnect() -> Result<()> {
    use crate::CheckedFileRead;
    use crate::EnvironmentConfigReadParams;
    use crate::FileSystemSandboxContext;
    use crate::connection::JsonRpcConnectionEvent;
    use codex_exec_server_protocol::JSONRPCMessage;
    use codex_exec_server_protocol::JSONRPCResponse;
    use codex_protocol::models::PermissionProfile;

    let mut original = controlled_rpc().await?;
    let replacement = controlled_rpc().await?;
    for peer in [&original, &replacement] {
        peer.client
            .rpc_client_without_recovery()?
            .checked_binary_file_read
            .store(true, Ordering::Release);
    }
    let sandbox = FileSystemSandboxContext::from_permission_profile(
        PermissionProfile::read_only(),
        "file:///workspace".parse()?,
    );
    let path = "file:///workspace/file".parse()?;
    let check = original.client.fs_read_file_stream_checked(
        &path,
        EnvironmentConfigReadParams {
            cwd: sandbox.cwd.clone(),
            config_paths: Vec::new(),
            requirements_paths: Vec::new(),
        },
        /*sandbox*/ None,
    );
    tokio::pin!(check);
    assert!(futures::poll!(check.as_mut()).is_pending());
    let Some(JSONRPCMessage::Request(request)) = original.requests.recv().await else {
        anyhow::bail!("expected a checked file read");
    };
    let empty = serde_json::json!({"layers": [], "cloudInsertionIndex": 0});
    original
        .responses
        .send(JsonRpcConnectionEvent::message(JSONRPCMessage::Response(
            JSONRPCResponse {
                id: request.id,
                result: serde_json::json!({
                    "path": path,
                    "root": sandbox.cwd,
                    "config": {"codexHomeDir": sandbox.cwd, "config": empty, "requirements": empty}
                }),
            },
        )))
        .await?;
    let Some(CheckedFileRead::NeedsPolicy(pending)) = check.await? else {
        anyhow::bail!("expected policy inputs before approval");
    };

    // Keep both transports alive. The resumed session also supports streams,
    // but it did not provide the settings used to grant this read.
    let resumed = replacement.client.rpc_client_without_recovery()?;
    original
        .client
        .inner
        .connection
        .lock()
        .unwrap()
        .set_status(ConnectionStatus::Connected(resumed));
    let approved = pending.open(&sandbox);
    tokio::pin!(approved);
    let result = futures::poll!(approved);
    assert!(
        replacement.requests.is_empty(),
        "stale authorization sent to the replacement"
    );
    assert!(original.requests.is_empty());
    assert!(matches!(
        result,
        std::task::Poll::Ready(Err(ExecServerError::Disconnected(_)))
    ));
    Ok(())
}
