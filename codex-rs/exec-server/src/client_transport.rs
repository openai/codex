use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::AsyncBufReadExt;
use tokio::io::AsyncReadExt;
use tokio::io::BufReader;
use tokio::process::Command;
use tokio::sync::OwnedSemaphorePermit;
use tokio::time::Instant;
use tokio::time::sleep;
use tokio::time::timeout;
use tokio::time::timeout_at;
use tokio_tungstenite::tungstenite::Error as WebSocketError;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_util::task::AbortOnDropHandle;
use tracing::Instrument;
use tracing::debug;
use tracing::instrument::WithSubscriber;
use tracing::warn;

use codex_api::AuthError;
use codex_api::AuthProvider;
use codex_http_client::HttpClientFactory;
use codex_http_client::Request;
use codex_http_client::RequestCompression;
use codex_protocol::shell_environment::scrub_non_inheritable_env_vars;
use codex_utils_rustls_provider::ensure_rustls_crypto_provider;
use codex_websocket_client::WebSocketConnection;
use codex_websocket_client::WebSocketConnector;
use codex_websocket_client::WebSocketTlsMode;
use http::HeaderMap;

use crate::ExecServerClient;
use crate::ExecServerError;
use crate::client::NoiseInitializeContext;
use crate::client::accepted::AcceptedConnectionSource;
use crate::client::is_environment_offline_error;
use crate::client::is_retryable_registry_error;
use crate::client::registry_recovery_retry_delay;
use crate::client_api::DEFAULT_REMOTE_EXEC_SERVER_CONNECT_TIMEOUT;
use crate::client_api::DEFAULT_REMOTE_EXEC_SERVER_INITIALIZE_TIMEOUT;
use crate::client_api::ExecServerClientConnectOptions;
use crate::client_api::ExecServerTransportParams;
use crate::client_api::NoiseRendezvousConnectArgs;
use crate::client_api::NoiseRendezvousConnectBundle;
use crate::client_api::NoiseRendezvousConnectProvider;
use crate::client_api::RemoteExecServerConnectArgs;
use crate::client_api::StdioExecServerCommand;
use crate::client_api::StdioExecServerConnectArgs;
use crate::connection::JsonRpcConnection;
use crate::connection::JsonRpcConnectionEvent;
use crate::noise_channel::NoiseChannelIdentity;
use crate::noise_relay::NoiseHarnessConnectionArgs;
use crate::noise_relay::noise_harness_connection_from_websocket_with_readiness;
use crate::noise_relay::noise_relay_websocket_config;
use crate::relay::HARNESS_KEY_VALIDATION_TIMEOUT;
use crate::relay::harness_connection_from_websocket;
use crate::trace_context::current_rendezvous_headers;

const MAX_STDIO_STDERR_LOG_LINE_LEN: u64 = 8 * 1024;
const ENVIRONMENT_CLIENT_NAME: &str = "codex-environment";
const INITIAL_REGISTRY_MAX_RETRIES: u32 = 4;
const REGISTRY_REQUEST_TIMEOUT: Duration = Duration::from_secs(6);
const INITIAL_REGISTRY_OPERATION_TIMEOUT: Duration = Duration::from_secs(14);
// Speculation may stop during a long boot. The offline window below starts
// independently, only once the provider reports successful preparation.
const SPECULATIVE_NOISE_RETRY_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const PROVISIONED_ENVIRONMENT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5 * 60);
// Leave time after executor validation for relay transit and RPC initialize.
const NOISE_RECOVERY_INITIALIZE_TIMEOUT: Duration =
    HARNESS_KEY_VALIDATION_TIMEOUT.saturating_add(Duration::from_secs(10));

fn initial_noise_args(
    bundle: NoiseRendezvousConnectBundle,
    identity: &NoiseChannelIdentity,
    http_client_factory: &HttpClientFactory,
) -> NoiseRendezvousConnectArgs {
    NoiseRendezvousConnectArgs {
        bundle,
        harness_identity: identity.clone(),
        client_name: ENVIRONMENT_CLIENT_NAME.to_string(),
        connect_timeout: DEFAULT_REMOTE_EXEC_SERVER_CONNECT_TIMEOUT,
        initialize_timeout: DEFAULT_REMOTE_EXEC_SERVER_INITIALIZE_TIMEOUT,
        resume_session_id: None,
        http_client_factory: http_client_factory.clone(),
    }
}

async fn connect_noise_bundle(
    provider: &dyn NoiseRendezvousConnectProvider,
    identity: &NoiseChannelIdentity,
) -> Result<NoiseRendezvousConnectBundle, ExecServerError> {
    timeout(
        REGISTRY_REQUEST_TIMEOUT,
        provider.connect_bundle(identity.public_key()),
    )
    .await
    .map_err(|_| {
        ExecServerError::EnvironmentRegistryRequest(
            codex_http_client::RouteAwareRequestError::Timeout,
        )
    })?
}

pub(crate) async fn connect_websocket_request(
    request: http::Request<()>,
    diagnostic_url: String,
    connector: WebSocketConnector,
    connect_timeout: Duration,
    use_loopback_direct: bool,
) -> Result<WebSocketConnection, ExecServerError> {
    let websocket_config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default();
    timeout(connect_timeout, async {
        if use_loopback_direct {
            connector
                .connect_loopback_direct(request, websocket_config)
                .await
        } else {
            connector.connect(request, websocket_config).await
        }
    })
    .await
    .map_err(|_| ExecServerError::WebSocketConnectTimeout {
        url: diagnostic_url.clone(),
        timeout: connect_timeout,
    })?
    .map(|(websocket, _)| websocket)
    .map_err(|source| ExecServerError::WebSocketConnect {
        url: diagnostic_url,
        source,
    })
}

pub(crate) async fn authenticate_websocket_request(
    request: &mut http::Request<()>,
    auth_provider: &dyn AuthProvider,
) -> Result<(), AuthError> {
    let url = request.uri().to_string();
    let signing_url = if let Some(rest) = url.strip_prefix("wss://") {
        format!("https://{rest}")
    } else if let Some(rest) = url.strip_prefix("ws://") {
        format!("http://{rest}")
    } else {
        url
    };
    let mut auth_request = Request::new(request.method().clone(), signing_url);
    // Intermediaries may rewrite WebSocket and hop-by-hop headers after signing.
    if let Some(host) = request.headers().get(http::header::HOST) {
        auth_request
            .headers
            .insert(http::header::HOST, host.clone());
    }
    let authenticated = auth_provider.apply_auth(auth_request).await?;
    if authenticated.method != *request.method() {
        return Err(AuthError::Build(
            "authentication changed the WebSocket request method".to_string(),
        ));
    }
    if authenticated.body.is_some() || authenticated.compression != RequestCompression::None {
        return Err(AuthError::Build(
            "authentication added a body or compression to the WebSocket request".to_string(),
        ));
    }

    let authenticated_websocket_url = websocket_url_from_authenticated_url(&authenticated.url)?;
    let authenticated_uri = authenticated_websocket_url.parse().map_err(|error| {
        AuthError::Build(format!("invalid authenticated WebSocket URL: {error}"))
    })?;
    let original_host = request.headers().get(http::header::HOST).cloned();
    for (name, value) in &authenticated.headers {
        if is_websocket_handshake_header(name) {
            if name == http::header::HOST && original_host.as_ref() == Some(value) {
                continue;
            }
            return Err(AuthError::Build(format!(
                "authentication changed WebSocket handshake header {name}"
            )));
        }
        request.headers_mut().insert(name, value.clone());
    }
    *request.uri_mut() = authenticated_uri;
    Ok(())
}

fn websocket_url_from_authenticated_url(url: &str) -> Result<String, AuthError> {
    let mut url = url::Url::parse(url)
        .map_err(|error| AuthError::Build(format!("invalid authenticated request URL: {error}")))?;
    let websocket_scheme = match url.scheme() {
        "https" => "wss",
        "http" => "ws",
        scheme => {
            return Err(AuthError::Build(format!(
                "authentication returned unsupported WebSocket URL scheme: {scheme}"
            )));
        }
    };
    url.set_scheme(websocket_scheme).map_err(|_| {
        AuthError::Build("failed to convert authenticated URL to WebSocket scheme".to_string())
    })?;
    Ok(url.into())
}

fn is_websocket_handshake_header(name: &http::header::HeaderName) -> bool {
    name == http::header::HOST
        || name == http::header::CONNECTION
        || name == http::header::UPGRADE
        || name == http::header::CONTENT_LENGTH
        || name == http::header::TRANSFER_ENCODING
        || name.as_str().starts_with("sec-websocket-")
}

/// Everything the recovery loop needs for one connection attempt.
///
/// An attempt may also carry a permit whose lifetime must extend until the
/// attempt finishes.
pub(crate) struct ReconnectAttempt {
    connection: JsonRpcConnection,
    options: ExecServerClientConnectOptions,
    attempt_permit: Option<OwnedSemaphorePermit>,
    noise_context: Option<NoiseInitializeContext>,
}

struct OpenNoiseRendezvousConnection {
    environment_id: String,
    executor_registration_id: String,
    stream_id: String,
    handshake_started: Instant,
    connection: JsonRpcConnection,
    pending_tasks: Vec<AbortOnDropHandle<()>>,
    options: ExecServerClientConnectOptions,
    handshake_ready: tokio::sync::oneshot::Receiver<Result<(), ExecServerError>>,
}

struct ReadyNoiseRendezvousConnection {
    connection: JsonRpcConnection,
    options: ExecServerClientConnectOptions,
    noise_context: NoiseInitializeContext,
}

struct SpeculativeNoiseConnection {
    environment_id: String,
    executor_registration_id: String,
    executor_public_key: crate::NoiseChannelPublicKey,
    handshake: SpeculativeHandshake,
}

enum SpeculativeHandshake {
    Connecting(AbortOnDropHandle<Result<ReadyNoiseRendezvousConnection, ExecServerError>>),
    Connected(Box<ReadyNoiseRendezvousConnection>),
}

impl SpeculativeNoiseConnection {
    fn spawn(args: NoiseRendezvousConnectArgs) -> Self {
        let environment_id = args.bundle.environment_id.clone();
        let executor_registration_id = args.bundle.executor_registration_id.clone();
        let executor_public_key = args.bundle.executor_public_key.clone();
        let task = tokio::spawn(
            ExecServerClient::establish_noise_rendezvous_connection(args)
                .in_current_span()
                .with_current_subscriber(),
        );
        Self {
            environment_id,
            executor_registration_id,
            executor_public_key,
            handshake: SpeculativeHandshake::Connecting(AbortOnDropHandle::new(task)),
        }
    }

    // The caller owns the candidate so it can take over an in-flight handshake
    // as soon as provisioning completes, even while this loop is suspended.
    async fn maintain(
        candidate: &mut Option<Self>,
        provider: &dyn NoiseRendezvousConnectProvider,
        identity: &NoiseChannelIdentity,
        http_client_factory: &HttpClientFactory,
    ) {
        let retry_key = uuid::Uuid::new_v4().to_string();
        let mut retries = 0;
        let can_retry = |error: &ExecServerError| {
            error.application_network_policy_denial().is_none()
                && error.is_retryable_preparation_error()
        };
        loop {
            let retryable = match candidate {
                None => match connect_noise_bundle(provider, identity).await {
                    Ok(bundle) => {
                        let args = initial_noise_args(bundle, identity, http_client_factory);
                        *candidate = Some(Self::spawn(args));
                        continue;
                    }
                    Err(error) => can_retry(&error),
                },
                Some(attempt) => match &mut attempt.handshake {
                    SpeculativeHandshake::Connecting(task) => match task.await {
                        Ok(Ok(ready)) => {
                            attempt.handshake = SpeculativeHandshake::Connected(Box::new(ready));
                            continue;
                        }
                        Ok(Err(error)) => can_retry(&error),
                        Err(_) => false,
                    },
                    SpeculativeHandshake::Connected(ready) => {
                        // A healthy socket needs no further registry lookups until provisioning.
                        let _ = ready
                            .connection
                            .disconnected_rx
                            .wait_for(|closed| *closed)
                            .await;
                        true
                    }
                },
            };
            *candidate = None;
            if !retryable {
                return;
            }
            sleep(registry_recovery_retry_delay(&retry_key, retries)).await;
            retries += 1;
        }
    }

    async fn reuse(
        self,
        bundle: &NoiseRendezvousConnectBundle,
    ) -> Option<ReadyNoiseRendezvousConnection> {
        if self.environment_id != bundle.environment_id
            || self.executor_registration_id != bundle.executor_registration_id
            || self.executor_public_key != bundle.executor_public_key
        {
            return None;
        }
        let mut ready = match self.handshake {
            SpeculativeHandshake::Connecting(task) => task.await.ok()?.ok()?,
            SpeculativeHandshake::Connected(ready) => *ready,
        };
        if *ready.connection.disconnected_rx.borrow() {
            return None;
        }
        // Time spent handshaking during setup shouldn't consume the RPC's budget.
        ready.options.initialize_timeout = DEFAULT_REMOTE_EXEC_SERVER_INITIALIZE_TIMEOUT;
        Some(ready)
    }
}

impl ReconnectAttempt {
    pub(crate) fn new(
        connection: JsonRpcConnection,
        options: ExecServerClientConnectOptions,
    ) -> Self {
        Self {
            connection,
            options,
            attempt_permit: None,
            noise_context: None,
        }
    }

    fn with_noise_context(
        connection: JsonRpcConnection,
        options: ExecServerClientConnectOptions,
        noise_context: NoiseInitializeContext,
    ) -> Self {
        Self {
            connection,
            options,
            attempt_permit: None,
            noise_context: Some(noise_context),
        }
    }

    pub(crate) fn with_attempt_permit(
        connection: JsonRpcConnection,
        options: ExecServerClientConnectOptions,
        attempt_permit: OwnedSemaphorePermit,
    ) -> Self {
        Self {
            connection,
            options,
            attempt_permit: Some(attempt_permit),
            noise_context: None,
        }
    }

    pub(crate) fn into_parts(
        self,
    ) -> (
        JsonRpcConnection,
        ExecServerClientConnectOptions,
        Option<OwnedSemaphorePermit>,
        Option<NoiseInitializeContext>,
    ) {
        (
            self.connection,
            self.options,
            self.attempt_permit,
            self.noise_context,
        )
    }
}

/// Reopens the transport for one logical exec-server client session.
///
/// URL connections reuse their configured endpoint. Noise connections retain
/// the harness identity but fetch a fresh single-use authorization bundle for
/// every physical connection attempt.
#[derive(Clone)]
pub(crate) enum ExecServerReconnectStrategy {
    Accepted(AcceptedConnectionSource),
    WebSocket {
        args: RemoteExecServerConnectArgs,
        http_headers: HeaderMap,
    },
    NoiseRendezvous {
        // Registration can renew; recovery still pins the executor's Noise identity.
        executor_public_key: crate::NoiseChannelPublicKey,
        provider: Arc<dyn NoiseRendezvousConnectProvider>,
        identity: NoiseChannelIdentity,
        client_name: String,
        connect_timeout: Duration,
        http_client_factory: HttpClientFactory,
    },
}

impl ExecServerReconnectStrategy {
    pub(crate) async fn resume(
        &self,
        session_id: &str,
        stage: &mut &'static str,
    ) -> Result<ReconnectAttempt, ExecServerError> {
        match self {
            Self::Accepted(source) => source.next_connection(session_id).await,
            Self::WebSocket { args, http_headers } => {
                *stage = "websocket_upgrade";
                let mut args = args.clone();
                args.resume_session_id = Some(session_id.to_string());
                let connection =
                    ExecServerClient::open_websocket_connection(&args, http_headers).await?;
                Ok(ReconnectAttempt::new(connection, args.into()))
            }
            Self::NoiseRendezvous {
                executor_public_key,
                provider,
                identity,
                client_name,
                connect_timeout,
                http_client_factory,
            } => {
                *stage = "registry_connect";
                let bundle = connect_noise_bundle(provider.as_ref(), identity).await?;
                if &bundle.executor_public_key != executor_public_key {
                    return Err(ExecServerError::Protocol(
                        "executor key changed during session recovery".to_string(),
                    ));
                }
                // An expired rendezvous URL can make the same executor register again.
                // Initialization must still resume the original session on that executor.
                *stage = "websocket_upgrade";
                let opened = ExecServerClient::open_noise_rendezvous_connection(
                    NoiseRendezvousConnectArgs {
                        bundle,
                        harness_identity: identity.clone(),
                        client_name: client_name.clone(),
                        connect_timeout: *connect_timeout,
                        initialize_timeout: NOISE_RECOVERY_INITIALIZE_TIMEOUT,
                        resume_session_id: Some(session_id.to_string()),
                        http_client_factory: http_client_factory.clone(),
                    },
                )
                .await?;
                *stage = "noise_handshake";
                let ready = ExecServerClient::finish_noise_rendezvous_connection(opened).await?;
                Ok(ReconnectAttempt::with_noise_context(
                    ready.connection,
                    ready.options,
                    ready.noise_context,
                ))
            }
        }
    }
}

impl ExecServerClient {
    /// Open the selected transport and run the common JSON-RPC initialization.
    /// Noise connection details are fetched here so reconnects get a fresh URL
    /// and authorization without replacing the harness identity.
    pub(crate) async fn connect_for_transport(
        transport_params: ExecServerTransportParams,
        http_client_factory: HttpClientFactory,
        started: &mut Option<Instant>,
        provisioning_deadline: &mut Option<Instant>,
    ) -> Result<Self, ExecServerError> {
        let (transport_params, deferred_readiness) = match transport_params {
            ExecServerTransportParams::Deferred(deferred) => {
                (deferred.transport, Some(deferred.readiness))
            }
            transport_params => (transport_params, None),
        };

        let mut speculative: Option<SpeculativeNoiseConnection> = None;
        let effective_provisioning_deadline = if let Some(mut readiness) = deferred_readiness {
            // Release the watch guard before awaiting any other branch of the race.
            let provisioned = async {
                match readiness.wait_for(Option::is_some).await {
                    Ok(status) => status.clone(),
                    Err(_) => None,
                }
            };
            tokio::pin!(provisioned);
            let report = if let ExecServerTransportParams::NoiseRendezvous { provider, identity } =
                &transport_params
            {
                tokio::select! {
                    biased;
                    // Provisioning wins even when the retry deadline expires in the same poll.
                    report = &mut provisioned => report,
                    _ = sleep(SPECULATIVE_NOISE_RETRY_TIMEOUT) => {
                        // Provisioning can wait indefinitely. Release even a healthy socket here.
                        speculative = None;
                        provisioned.await
                    }
                    () = SpeculativeNoiseConnection::maintain(
                        &mut speculative,
                        provider.as_ref(),
                        identity,
                        &http_client_factory,
                    ) => provisioned.await,
                }
            } else {
                provisioned.await
            };
            let Some(result) = report else {
                return Err(ExecServerError::Disconnected(
                    "environment unavailable: environment provisioning ended before completion"
                        .to_string(),
                ));
            };
            result.map_err(ExecServerError::ProvisioningFailed)?;
            Some(
                *provisioning_deadline.get_or_insert_with(|| {
                    Instant::now() + PROVISIONED_ENVIRONMENT_CONNECT_TIMEOUT
                }),
            )
        } else {
            None
        };

        *started = Some(Instant::now());
        let websocket = match transport_params {
            ExecServerTransportParams::Deferred(_) => {
                return Err(ExecServerError::Protocol(
                    "nested deferred exec-server transports are unsupported".to_string(),
                ));
            }
            ExecServerTransportParams::WebSocketUrl {
                websocket_url,
                connect_timeout,
                initialize_timeout,
                http_headers,
            } => (
                websocket_url,
                connect_timeout,
                initialize_timeout,
                http_headers,
            ),
            ExecServerTransportParams::NoiseRendezvous { provider, identity } => {
                let (ready, executor_public_key) = Self::open_initial_noise_rendezvous_connection(
                    provider.as_ref(),
                    &identity,
                    &http_client_factory,
                    effective_provisioning_deadline,
                    speculative,
                )
                .await?;
                let reconnect_strategy = ExecServerReconnectStrategy::NoiseRendezvous {
                    executor_public_key,
                    provider,
                    identity,
                    client_name: ENVIRONMENT_CLIENT_NAME.to_string(),
                    connect_timeout: DEFAULT_REMOTE_EXEC_SERVER_CONNECT_TIMEOUT,
                    http_client_factory,
                };
                return Self::connect_with_recovery_and_noise_context(
                    ready.connection,
                    ready.options,
                    Some(reconnect_strategy),
                    ready.noise_context,
                )
                .await;
            }
            ExecServerTransportParams::StdioCommand {
                command,
                initialize_timeout,
            } => {
                return Self::connect_stdio_command(StdioExecServerConnectArgs {
                    command,
                    client_name: ENVIRONMENT_CLIENT_NAME.to_string(),
                    initialize_timeout,
                    resume_session_id: None,
                })
                .await;
            }
        };
        let (websocket_url, connect_timeout, initialize_timeout, http_headers) = websocket;
        Self::connect_websocket_with_headers(
            RemoteExecServerConnectArgs {
                websocket_url,
                client_name: ENVIRONMENT_CLIENT_NAME.to_string(),
                connect_timeout,
                initialize_timeout,
                resume_session_id: None,
                http_client_factory,
            },
            http_headers,
        )
        .await
    }

    #[tracing::instrument(name = "codex.exec_server.remote.noise.connect", skip_all)]
    async fn open_initial_noise_rendezvous_connection(
        provider: &dyn NoiseRendezvousConnectProvider,
        identity: &NoiseChannelIdentity,
        http_client_factory: &HttpClientFactory,
        provisioning_deadline: Option<Instant>,
        mut speculative: Option<SpeculativeNoiseConnection>,
    ) -> Result<(ReadyNoiseRendezvousConnection, crate::NoiseChannelPublicKey), ExecServerError>
    {
        let mut deadline = Instant::now() + INITIAL_REGISTRY_OPERATION_TIMEOUT;
        let retry_key = uuid::Uuid::new_v4().to_string();
        let mut retries = 0;
        let mut refreshed_unauthorized_bundle = false;
        let connect_bundle = || connect_noise_bundle(provider, identity);
        let mut result = connect_bundle().await;
        loop {
            let bundle = match result {
                Ok(bundle) => bundle,
                Err(error) => {
                    // A provisioned executor may be resuming after an earlier ready
                    // report. Only offline responses get the longer, fixed deadline.
                    let retry_deadline = match provisioning_deadline {
                        Some(deadline) if is_environment_offline_error(&error) => deadline,
                        _ if is_retryable_registry_error(&error)
                            && retries < INITIAL_REGISTRY_MAX_RETRIES =>
                        {
                            deadline
                        }
                        _ => return Err(error),
                    };
                    // Session resumption owns its separate recovery deadline.
                    let delay = registry_recovery_retry_delay(&retry_key, retries);
                    retries += 1;
                    result = match timeout_at(retry_deadline, async {
                        sleep(delay).await;
                        connect_bundle().await
                    })
                    .await
                    {
                        Ok(result) => result,
                        Err(_) => return Err(error),
                    };
                    continue;
                }
            };
            // Recovery may authorize a different registration when provisioning finishes.
            if let Some(candidate) = speculative.take()
                && let Some(ready) = candidate.reuse(&bundle).await
            {
                return Ok((ready, bundle.executor_public_key));
            }
            let executor_public_key = bundle.executor_public_key.clone();
            let args = initial_noise_args(bundle, identity, http_client_factory);
            match Self::establish_noise_rendezvous_connection(args).await {
                Err(ExecServerError::WebSocketConnect {
                    source: WebSocketError::Http(response),
                    ..
                }) if !refreshed_unauthorized_bundle
                    && response.status() == http::StatusCode::UNAUTHORIZED =>
                {
                    refreshed_unauthorized_bundle = true;
                    deadline = Instant::now() + INITIAL_REGISTRY_OPERATION_TIMEOUT;
                    retries = 0;
                    result = connect_bundle().await;
                }
                result => return Ok((result?, executor_public_key)),
            }
        }
    }

    pub async fn connect_websocket(
        args: RemoteExecServerConnectArgs,
    ) -> Result<Self, ExecServerError> {
        Self::connect_websocket_with_headers(args, HeaderMap::new()).await
    }

    async fn connect_websocket_with_headers(
        args: RemoteExecServerConnectArgs,
        http_headers: HeaderMap,
    ) -> Result<Self, ExecServerError> {
        let connection = Self::open_websocket_connection(&args, &http_headers).await?;
        let options = args.clone().into();
        Self::connect_with_recovery(
            connection,
            options,
            Some(ExecServerReconnectStrategy::WebSocket { args, http_headers }),
        )
        .await
    }

    pub(crate) async fn open_websocket_connection(
        args: &RemoteExecServerConnectArgs,
        http_headers: &HeaderMap,
    ) -> Result<JsonRpcConnection, ExecServerError> {
        ensure_rustls_crypto_provider();
        let websocket_url = args.websocket_url.clone();
        let connect_timeout = args.connect_timeout;
        let mut request = websocket_url
            .as_str()
            .into_client_request()
            .map_err(|source| ExecServerError::WebSocketConnect {
                url: websocket_url.clone(),
                source,
            })?;
        request.headers_mut().extend(http_headers.clone());
        let connector = WebSocketConnector::new_with_tls_mode(
            &args.http_client_factory,
            WebSocketTlsMode::TungsteniteDefault,
        )
        .map_err(|error| ExecServerError::WebSocketConfiguration(error.to_string()))?;
        let stream = connect_websocket_request(
            request,
            websocket_url.clone(),
            connector,
            connect_timeout,
            !http_headers.is_empty() && websocket_url.starts_with("ws://"),
        )
        .await?;

        let connection_label = format!("exec-server websocket {websocket_url}");
        let connection = if is_rendezvous_harness_url(&websocket_url) {
            harness_connection_from_websocket(stream, connection_label)
        } else {
            JsonRpcConnection::from_websocket(stream, connection_label)
        };
        Ok(connection)
    }

    /// Connect to one exec-server through an authenticated rendezvous stream
    /// using a caller-supplied single-use authorization bundle.
    ///
    /// The executor key is pinned before JSON-RPC starts; the websocket carries
    /// only ciphertext after that. Environment-managed connections use a
    /// retained [`NoiseRendezvousConnectProvider`] so recovery can fetch a fresh
    /// bundle for each reconnect.
    #[tracing::instrument(
        name = "codex.exec_server.remote.harness.connect",
        skip_all,
        fields(
            otel.kind = "client",
            otel.name = "codex.exec_server.remote.harness.connect",
        )
    )]
    pub async fn connect_noise_rendezvous(
        args: NoiseRendezvousConnectArgs,
    ) -> Result<Self, ExecServerError> {
        let ready = Self::establish_noise_rendezvous_connection(args).await?;
        Self::connect_with_recovery_and_noise_context(
            ready.connection,
            ready.options,
            /*reconnect_strategy*/ None,
            ready.noise_context,
        )
        .await
    }

    async fn establish_noise_rendezvous_connection(
        args: NoiseRendezvousConnectArgs,
    ) -> Result<ReadyNoiseRendezvousConnection, ExecServerError> {
        let opened = Self::open_noise_rendezvous_connection(args).await?;
        Self::finish_noise_rendezvous_connection(opened).await
    }

    #[tracing::instrument(
        name = "codex.exec_server.remote.noise.websocket_connect",
        skip_all,
        fields(
            otel.kind = "client",
            otel.name = "codex.exec_server.remote.noise.websocket_connect",
            environment_id = %args.bundle.environment_id,
            executor_registration_id = %args.bundle.executor_registration_id,
        )
    )]
    async fn open_noise_rendezvous_connection(
        args: NoiseRendezvousConnectArgs,
    ) -> Result<OpenNoiseRendezvousConnection, ExecServerError> {
        ensure_rustls_crypto_provider();
        // Keep the registry-issued URL, key, and authorization together for this
        // connection attempt.
        let NoiseRendezvousConnectArgs {
            bundle,
            harness_identity,
            client_name,
            connect_timeout,
            initialize_timeout,
            resume_session_id,
            http_client_factory,
        } = args;
        let NoiseRendezvousConnectBundle {
            http_headers,
            websocket_url,
            environment_id,
            executor_registration_id,
            executor_public_key,
            harness_key_authorization,
        } = bundle;
        let diagnostic_url = websocket_url
            .split(['?', '#'])
            .next()
            .unwrap_or(websocket_url.as_str())
            .to_string();
        let mut request = websocket_url
            .as_str()
            .into_client_request()
            .map_err(|source| ExecServerError::WebSocketConnect {
                url: diagnostic_url.clone(),
                source,
            })?;
        if !http_headers.is_empty() && request.uri().scheme_str() != Some("wss") {
            return Err(ExecServerError::Protocol(
                "Noise WebSocket admission headers require wss://".to_string(),
            ));
        }
        for (name, value) in &http_headers {
            if is_websocket_handshake_header(name) {
                return Err(ExecServerError::Protocol(
                    "invalid Noise WebSocket admission header".to_string(),
                ));
            }
            let mut value = value.clone();
            value.set_sensitive(true);
            request.headers_mut().insert(name, value);
        }
        request.headers_mut().extend(current_rendezvous_headers());
        let (stream, _) = timeout(
            connect_timeout,
            WebSocketConnector::new_with_tls_mode(
                &http_client_factory,
                WebSocketTlsMode::TungsteniteDefault,
            )
            .map_err(|error| ExecServerError::WebSocketConfiguration(error.to_string()))?
            .with_tcp_nodelay()
            .connect(request, noise_relay_websocket_config()),
        )
        .await
        .map_err(|_| ExecServerError::WebSocketConnectTimeout {
            url: diagnostic_url.clone(),
            timeout: connect_timeout,
        })?
        .map_err(|source| ExecServerError::WebSocketConnect {
            url: diagnostic_url.clone(),
            source,
        })?;

        let connection_label = format!("Noise exec-server rendezvous websocket {diagnostic_url}");
        let mut connection = noise_harness_connection_from_websocket_with_readiness(
            stream,
            NoiseHarnessConnectionArgs {
                connection_label,
                environment_id: environment_id.clone(),
                executor_registration_id: executor_registration_id.clone(),
                identity: harness_identity,
                responder_public_key: executor_public_key,
                harness_key_authorization,
            },
        );
        // Until RpcClient can take ownership, close the socket if the handshake
        // fails or an enclosing deadline cancels the attempt.
        let pending_tasks = connection
            .connection
            .task_handles
            .drain(..)
            .map(AbortOnDropHandle::new)
            .collect();
        Ok(OpenNoiseRendezvousConnection {
            environment_id,
            executor_registration_id,
            stream_id: connection.stream_id,
            handshake_started: connection.handshake_started,
            connection: connection.connection,
            pending_tasks,
            options: ExecServerClientConnectOptions {
                client_name,
                initialize_timeout,
                resume_session_id,
            },
            handshake_ready: connection.handshake_ready,
        })
    }

    #[tracing::instrument(
        name = "codex.exec_server.remote.noise.handshake",
        skip_all,
        parent = initialize_span,
        fields(
            otel.kind = "client",
            otel.name = "codex.exec_server.remote.noise.handshake",
        )
    )]
    async fn wait_for_noise_handshake(
        connection: &mut OpenNoiseRendezvousConnection,
        deadline: Instant,
        initialize_timeout: Duration,
        initialize_span: &tracing::Span,
    ) -> Result<(), ExecServerError> {
        match timeout_at(deadline, &mut connection.handshake_ready).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(ExecServerError::Disconnected(
                "Noise harness handshake failed before connection became ready".to_string(),
            )),
            Err(_) => {
                tracing::event!(
                    name: "codex.exec_server.noise_handshake_failed",
                    target: "codex_otel.trace_safe",
                    tracing::Level::WARN,
                    event.name = "codex.exec_server.noise_handshake_failed",
                    noise_event = "handshake",
                    noise_outcome = "failed",
                    noise_side = "harness",
                    noise_reason = "timeout",
                    timeout_ms = initialize_timeout.as_millis() as u64,
                    elapsed_ms = connection.handshake_started.elapsed().as_millis() as u64,
                    environment_id = %connection.environment_id,
                    executor_registration_id = %connection.executor_registration_id,
                    stream_id = %connection.stream_id,
                );
                Err(ExecServerError::InitializeTimedOut {
                    timeout: initialize_timeout,
                })
            }
        }
    }

    async fn finish_noise_rendezvous_connection(
        mut connection: OpenNoiseRendezvousConnection,
    ) -> Result<ReadyNoiseRendezvousConnection, ExecServerError> {
        // Preserve the legacy initialize request span as the post-WebSocket
        // startup parent while making its two child operations visible.
        let initialize_timeout = connection.options.initialize_timeout;
        let noise_context = NoiseInitializeContext {
            executor_registration_id: connection.executor_registration_id.clone(),
            span: tracing::info_span!(
                "codex.exec_server.request",
                otel.kind = "client",
                otel.name = "initialize",
                method = "initialize",
            ),
            timeout_for_error: initialize_timeout,
        };
        let deadline = Instant::now() + initialize_timeout;
        let readiness = Self::wait_for_noise_handshake(
            &mut connection,
            deadline,
            initialize_timeout,
            &noise_context.span,
        )
        .await;
        if let Err(mut error) = readiness {
            // Before readiness, the transport reports the reason through the
            // connection event channel, but no RpcClient is reading it yet.
            if matches!(error, ExecServerError::Disconnected(_))
                && let Ok(JsonRpcConnectionEvent::Disconnected {
                    reason: Some(reason),
                }) = connection.connection.incoming_rx.try_recv()
            {
                error = ExecServerError::Disconnected(format!(
                    "Noise harness handshake failed before connection became ready: {reason}"
                ));
            }
            return Err(error);
        }
        connection.connection.task_handles.extend(
            connection
                .pending_tasks
                .into_iter()
                .map(AbortOnDropHandle::detach),
        );
        let mut options = connection.options;
        options.initialize_timeout = deadline.saturating_duration_since(Instant::now());
        Ok(ReadyNoiseRendezvousConnection {
            connection: connection.connection,
            options,
            noise_context,
        })
    }

    pub(crate) async fn connect_stdio_command(
        args: StdioExecServerConnectArgs,
    ) -> Result<Self, ExecServerError> {
        let mut child = stdio_command_process(&args.command)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(ExecServerError::Spawn)?;

        let stdin = child.stdin.take().ok_or_else(|| {
            ExecServerError::Protocol("spawned exec-server command has no stdin".to_string())
        })?;
        let stdout = child.stdout.take().ok_or_else(|| {
            ExecServerError::Protocol("spawned exec-server command has no stdout".to_string())
        })?;
        if let Some(stderr) = child.stderr.take() {
            tokio::spawn(async move {
                let mut reader = BufReader::new(stderr);
                let mut line = Vec::new();
                loop {
                    line.clear();
                    match (&mut reader)
                        .take(MAX_STDIO_STDERR_LOG_LINE_LEN)
                        .read_until(b'\n', &mut line)
                        .await
                    {
                        Ok(0) => break,
                        Ok(_) => {
                            let line = line.strip_suffix(b"\n").unwrap_or(&line);
                            let line = line.strip_suffix(b"\r").unwrap_or(line);
                            let line = String::from_utf8_lossy(line);
                            debug!("exec-server stdio stderr: {line}");
                        }
                        Err(err) => {
                            warn!("failed to read exec-server stdio stderr: {err}");
                            break;
                        }
                    }
                }
            });
        }

        Self::connect(
            JsonRpcConnection::client_from_stdio(
                stdout,
                stdin,
                "exec-server stdio command".to_string(),
            )
            .with_child_process(child),
            args.into(),
        )
        .await
    }
}

fn is_rendezvous_harness_url(websocket_url: &str) -> bool {
    let Some((_path, query)) = websocket_url.split_once('?') else {
        return false;
    };
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .any(|(key, value)| key == "role" && value == "harness")
}

fn stdio_command_process(stdio_command: &StdioExecServerCommand) -> Command {
    let mut command = Command::from(codex_utils_process::background_command(
        &stdio_command.program,
    ));
    command.args(&stdio_command.args);
    command.envs(&stdio_command.env);
    scrub_non_inheritable_env_vars(command.as_std_mut());
    if let Some(cwd) = &stdio_command.cwd {
        command.current_dir(cwd);
    }
    #[cfg(unix)]
    command.process_group(0);
    command
}

#[cfg(test)]
#[path = "client_transport_tests.rs"]
mod tests;
