//! Explicit connection refresh after a planned executor replacement.
//!
//! Ordinary recovery tries to resume the same executor session after a transient
//! disconnect. Replacement needs a fresh session, without waiting for old recovery
//! to give up. The caller supplies the ordering: register the replacement first,
//! then refresh. Executor identity stays inside this connection layer.
//!
//! Flow: fresh registry lookup -> reuse or retire session -> connect if needed ->
//! live status probe. The lazy client and its `Environment` remain the same objects;
//! only the underlying `ExecServerClient` may change. The public caller contract is on
//! `Environment::refresh_connection`.
//!
//! Two races determine the synchronization here. A client installed during the
//! lookup makes that lookup stale, so refresh checks again. A connection attempt
//! cancelled by refresh must never install later. Cancellation and installation
//! synchronize on the `current_client` lock; acquire `reconnect` first when both are needed.
//! `refresh_lock` serializes only explicit refreshes; ordinary connection and recovery
//! work can continue concurrently. Retiring an environment is terminal for all its
//! handles and prevents later connection attempts from publishing state.

use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::time::Duration;

use futures::future::BoxFuture;
use tokio::sync::OnceCell;
use tokio::sync::watch;
use tokio::time::Instant;
use tokio::time::sleep;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use super::ConnectionResult;
use super::ConnectionStatus;
use super::ENVIRONMENT_CONNECTION_RETIRED;
use super::ExecServerClient;
use super::ExecServerError;
use super::Inner;
use super::LazyRemoteExecServerClient;
use super::fail_all_in_flight_work;
use super::is_retryable_registry_error;
use super::is_transport_closed_error;
use super::registry_recovery_retry_delay;
use crate::ConnectionAttemptOutcome;
use crate::EnvironmentConnectionState;
use crate::NoiseChannelPublicKey;
use crate::client_api::DEFAULT_REMOTE_EXEC_SERVER_CONNECT_TIMEOUT;
use crate::client_api::ExecServerTransportParams;
use crate::client_api::NoiseRendezvousConnectBundle;
use crate::client_api::NoiseRendezvousConnectProvider;
use crate::client_transport::ExecServerReconnectStrategy;

const STARTUP_TRANSPORT_RETRY_TIMEOUT: Duration = Duration::from_secs(5);
const EXECUTOR_REPLACED: &str = "exec-server executor was replaced";

/// Shared startup/reconnect result plus cancellation for work superseded by refresh.
/// The optional transport carries a refresh lookup's bundle into the normal connector.
#[derive(Default)]
pub(super) struct ConnectionAttempt {
    pub(super) result: OnceCell<ConnectionResult>,
    pub(super) cancelled: CancellationToken,
    pub(super) transport: Option<ExecServerTransportParams>,
}

struct ConnectionObservation<'a> {
    started: Option<Instant>,
    outcome: ConnectionAttemptOutcome,
    observer: Option<&'a super::ConnectionObserver>,
}

impl Drop for ConnectionObservation<'_> {
    fn drop(&mut self) {
        if let (Some(started), Some(observer)) = (self.started, self.observer) {
            observer(started.elapsed(), self.outcome);
        }
    }
}

// Use the compared bundle intact for the first connection: address, key and authorization
// belong together. Later lookups, including authorization refresh, use the real provider.
struct PrefetchedConnectProvider {
    bundle: StdMutex<Option<NoiseRendezvousConnectBundle>>,
    provider: Arc<dyn NoiseRendezvousConnectProvider>,
}

impl NoiseRendezvousConnectProvider for PrefetchedConnectProvider {
    fn connect_bundle(
        &self,
        harness_public_key: NoiseChannelPublicKey,
    ) -> BoxFuture<'_, Result<NoiseRendezvousConnectBundle, ExecServerError>> {
        Box::pin(async move {
            let bundle = self
                .bundle
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            match bundle {
                Some(bundle) => Ok(bundle),
                None => self.provider.connect_bundle(harness_public_key).await,
            }
        })
    }
}

impl LazyRemoteExecServerClient {
    pub(crate) async fn retire_connection(&self) -> Result<(), ExecServerError> {
        let mut completion = self
            .retirement
            .get_or_init(|| async {
                let client = {
                    let mut reconnect = self
                        .reconnect
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let mut current = self
                        .current_client
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    self.retired.cancel();
                    self.startup.cancelled.cancel();
                    if let Some(attempt) = reconnect.take() {
                        attempt.cancelled.cancel();
                    }
                    let client = current.take();
                    if let Some(client) = &client {
                        client.inner.retired.cancel();
                    }
                    client
                };

                // A caller can time out while cleanup is still in progress.
                let (finished, completion) = watch::channel(false);
                let state = self.environment_connection_state_tx.clone();
                tokio::spawn(async move {
                    if let Some(client) = client {
                        client.inner.retire(ENVIRONMENT_CONNECTION_RETIRED).await;
                    }
                    state.send_replace(EnvironmentConnectionState::Disconnected);
                    finished.send_replace(true);
                });
                completion
            })
            .await
            .clone();
        completion
            .wait_for(|finished| *finished)
            .await
            .map(drop)
            .map_err(|_| {
                ExecServerError::Disconnected(
                    "exec-server environment connection retirement did not complete".to_owned(),
                )
            })
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "serialize explicit refreshes, not ordinary connection or recovery attempts"
    )]
    pub(crate) async fn refresh_connection(&self) -> Result<(), ExecServerError> {
        let _refresh = self.refresh_lock.lock().await;
        let (previous, attempt) = loop {
            self.ensure_not_retired()?;
            let observed = self.cached_client();
            let observed_registration = observed
                .as_ref()
                .and_then(ExecServerClient::executor_registration_id);
            let mut transport = self.transport_params.clone().ok_or_else(|| {
                ExecServerError::Protocol(
                    "connection refresh requires a Noise registry".to_string(),
                )
            })?;
            let target = match &mut transport {
                ExecServerTransportParams::Deferred(deferred) => &mut deferred.transport,
                transport => transport,
            };
            let ExecServerTransportParams::NoiseRendezvous { provider, identity } = target else {
                return Err(ExecServerError::Protocol(
                    "connection refresh requires a Noise registry".to_string(),
                ));
            };
            // This lookup is independent of the old session and its recovery deadline.
            let bundle = tokio::select! {
                biased;
                _ = self.retired.cancelled() => return Err(ExecServerError::Disconnected(
                    ENVIRONMENT_CONNECTION_RETIRED.to_owned(),
                )),
                bundle = timeout(
                    DEFAULT_REMOTE_EXEC_SERVER_CONNECT_TIMEOUT,
                    provider.connect_bundle(identity.public_key()),
                ) => bundle,
            }
            .map_err(|_| {
                ExecServerError::EnvironmentRegistryRequest(
                    codex_http_client::RouteAwareRequestError::Timeout,
                )
            })??;
            let executor_public_key = bundle.executor_public_key.clone();
            let executor_registration_id = bundle.executor_registration_id.clone();
            *provider = Arc::new(PrefetchedConnectProvider {
                bundle: StdMutex::new(Some(bundle)),
                provider: Arc::clone(provider),
            });

            let mut reconnect = self
                .reconnect
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.ensure_not_retired()?;
            let current = self
                .current_client
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // A new client makes the lookup stale. Recovery can also renew the
            // registration on the same client, so compare it under the connection lock.
            if !match (&observed, &*current) {
                (Some(observed), Some(current)) => Arc::ptr_eq(&observed.inner, &current.inner),
                (None, None) => true,
                _ => false,
            } {
                continue;
            }
            if let Some(client) = current.as_ref() {
                let connection = client
                    .inner
                    .connection
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if connection.executor_registration_id != observed_registration {
                    continue;
                }
                // Preserve same-executor recovery; the final probe fails fast if still recovering.
                if !matches!(connection.status, ConnectionStatus::Failed(_))
                    && connection.executor_registration_id.as_ref()
                        == Some(&executor_registration_id)
                    && matches!(
                        client.inner.reconnect_strategy.as_ref(),
                        Some(ExecServerReconnectStrategy::NoiseRendezvous {
                            executor_public_key: key, ..
                        }) if key == &executor_public_key
                    )
                {
                    break (current.clone(), None);
                }
                // Claim retirement before recovery can install another registration.
                // Transport shutdown and pending-work cleanup happen outside these locks.
                client.inner.retired.cancel();
            }
            // Cancellation and connection installation use the same lock. A late
            // handshake cannot install a client after its attempt has been superseded.
            self.startup.cancelled.cancel();
            if let Some(attempt) = reconnect.as_ref() {
                attempt.cancelled.cancel();
            }
            self.environment_connection_state_tx
                .send_replace(EnvironmentConnectionState::Disconnected);
            let attempt = Arc::new(ConnectionAttempt {
                transport: Some(transport),
                ..Default::default()
            });
            *reconnect = Some(Arc::clone(&attempt));
            break (current.clone(), Some(attempt));
        };
        let client = match attempt {
            Some(attempt) => {
                if let Some(previous) = previous {
                    previous.inner.retire(EXECUTOR_REPLACED).await;
                }
                let result = attempt
                    .result
                    .get_or_init(|| self.connect_with_retry(&attempt))
                    .await
                    .clone();
                let mut reconnect = self
                    .reconnect
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if reconnect
                    .as_ref()
                    .is_some_and(|current| Arc::ptr_eq(current, &attempt))
                {
                    *reconnect = None;
                }
                result.map_err(ExecServerError::ConnectionAttempt)?
            }
            None => previous.ok_or_else(|| {
                ExecServerError::Protocol("current executor session is missing".to_string())
            })?,
        };
        // Metadata may be cached; readiness requires a live, non-recovering probe.
        client.environment_status().await.map(drop)
    }

    /// Run one shared setup operation. Registry failures have their own bounded retry policy;
    /// only transient transport or initialization failures admit another physical attempt.
    pub(super) fn connect_with_retry<'a>(
        &'a self,
        attempt: &'a ConnectionAttempt,
    ) -> BoxFuture<'a, ConnectionResult> {
        Box::pin(async move {
            let mut provisioning_deadline = None;
            let mut result = self.connect_once(attempt, &mut provisioning_deadline).await;
            if !self.can_reconnect() || !retry_startup_transport(&result) {
                return result;
            }
            let deadline = Instant::now() + STARTUP_TRANSPORT_RETRY_TIMEOUT;
            let retry_key = uuid::Uuid::new_v4().to_string();
            let mut retry = 0;
            loop {
                let delay = registry_recovery_retry_delay(&retry_key, retry);
                retry = retry.saturating_add(1);
                tokio::select! {
                    biased;
                    _ = attempt.cancelled.cancelled() => return Err(Arc::new(ExecServerError::Disconnected("connection attempt was superseded".to_string()))),
                    _ = sleep(delay.min(deadline.saturating_duration_since(Instant::now()))) => {},
                }
                if Instant::now() >= deadline {
                    return result;
                }
                // Bound retry admission, not the duration of a registry or transport phase.
                result = self.connect_once(attempt, &mut provisioning_deadline).await;
                if !retry_startup_transport(&result) {
                    return result;
                }
            }
        })
    }

    #[tracing::instrument(name = "codex.exec_server.remote.connect", skip_all)]
    fn connect_once<'a>(
        &'a self,
        attempt: &'a ConnectionAttempt,
        provisioning_deadline: &'a mut Option<Instant>,
    ) -> BoxFuture<'a, ConnectionResult> {
        // Keep the transport future out of every caller's async layout, including
        // the CLI entry point, which otherwise exceeds rustc's query-depth limit.
        Box::pin(async move {
            let transport = attempt
                .transport
                .as_ref()
                .or(self.transport_params.as_ref())
                .ok_or_else(|| {
                    Arc::new(ExecServerError::Protocol(
                        "missing transport params for lazy exec-server connection".to_string(),
                    ))
                })?;
            let mut observation = ConnectionObservation {
                started: None,
                outcome: ConnectionAttemptOutcome::Cancelled,
                observer: (self.cached_client().is_none() && attempt.transport.is_none())
                    .then(|| self.connection_observer.get())
                    .flatten(),
            };
            let result = tokio::select! {
                biased;
                _ = attempt.cancelled.cancelled() => return Err(Arc::new(ExecServerError::Disconnected("connection attempt was superseded".to_string()))),
                result = ExecServerClient::connect_for_transport(transport.clone(), self.http_client_factory.clone(), &mut observation.started, provisioning_deadline) => result,
            };
            let client = result.map_err(|error| {
                observation.outcome = ConnectionAttemptOutcome::Failure;
                Arc::new(error)
            })?;
            // Cancellation can race with a completed handshake. Recheck before attaching
            // state or installing the client, under the same lock used by refresh.
            {
                let mut current = self
                    .current_client
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if !attempt.cancelled.is_cancelled() && !self.retired.is_cancelled() {
                    client.attach_environment_connection_state(
                        self.environment_connection_state_tx.clone(),
                    );
                    *current = Some(client.clone());
                    observation.outcome = ConnectionAttemptOutcome::Success;
                    return Ok(client);
                }
            }
            client.inner.retire(EXECUTOR_REPLACED).await;
            Err(Arc::new(ExecServerError::Disconnected(
                "connection attempt was superseded".to_string(),
            )))
        })
    }
}

fn retry_startup_transport(result: &ConnectionResult) -> bool {
    result.as_ref().is_err_and(|error| {
        !is_retryable_registry_error(error)
            && (error.is_retryable_preparation_error() || is_transport_closed_error(error))
    })
}

impl Inner {
    async fn retire(self: &Arc<Self>, reason: &'static str) {
        let message = reason.to_owned();
        let rpc_client = {
            let mut connection = self
                .connection
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // Detach before a later transport completion can publish stale state.
            connection.environment_connection_state_tx =
                watch::channel(EnvironmentConnectionState::Disconnected).0;
            let rpc_client = match &connection.status {
                ConnectionStatus::Connected(client) => Some(Arc::clone(client)),
                ConnectionStatus::Recovering | ConnectionStatus::Failed(_) => None,
            };
            self.retired.cancel();
            connection.set_status(ConnectionStatus::Failed(
                super::ConnectionFailure::Disconnected(message.clone()),
            ));
            rpc_client
        };
        self.connection_changed.send_replace(());
        // Drain pending RPCs before stream cleanup, which may wait for other work.
        if let Some(rpc_client) = rpc_client {
            rpc_client.close_transport().await;
        }
        fail_all_in_flight_work(self, message).await;
    }
}

#[cfg(test)]
#[path = "client_refresh_tests.rs"]
mod tests;
