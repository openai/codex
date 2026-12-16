//! Cancel remote MCP work when its local response future is dropped.

use std::future::Future;
use std::time::Duration;

use rmcp::Peer;
use rmcp::RoleClient;
use rmcp::model::CancelledNotificationParam;
use rmcp::model::ClientRequest;
use rmcp::model::RequestId;
use rmcp::model::ServerResult;
use rmcp::service::PeerRequestOptions;
use rmcp::service::ServiceError;
use tokio::runtime::Handle;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

tokio::task_local! {
    static REQUEST_SCOPE: RequestScope;
}

/// Tracks cancellation writes for one chat's requests on a shared stdio transport.
#[derive(Clone)]
pub struct RequestScope {
    runtime: Handle,
    cancellation: CancellationToken,
    pending: TaskTracker,
}

impl RequestScope {
    pub fn new(runtime: Handle, cancellation: CancellationToken) -> Self {
        Self {
            runtime,
            cancellation,
            pending: TaskTracker::new(),
        }
    }

    pub(crate) fn for_task() -> Self {
        REQUEST_SCOPE
            .try_with(Clone::clone)
            .unwrap_or_else(|_| Self::new(Handle::current(), CancellationToken::new()))
    }

    async fn send<T: Send + 'static>(
        &self,
        peer: Peer<RoleClient>,
        request: ClientRequest,
        options: PeerRequestOptions,
        on_response: impl FnOnce(ServerResult) -> T + Send + 'static,
    ) -> Result<T, ServiceError> {
        let cancellation = self.cancellation.child_token();
        let _cancel_on_drop = cancellation.clone().drop_guard();
        // The transport must make progress even if the caller stops polling its future.
        // Register before the task checks cancellation so a racing release observes it.
        let send = async move {
            let handle = tokio::select! {
                biased;
                () = cancellation.cancelled() => return Err(ServiceError::Cancelled { reason: None }),
                result = peer.send_request_with_option(request, options) => result?,
            };
            let id = handle.id.clone();
            tokio::select! {
                biased;
                // Arm task cancellation before the worker finishes. The caller may
                // never poll the join handle again after the server accepts the job.
                result = handle.await_response() => result.map(on_response),
                () = cancellation.cancelled() => {
                    notify_cancelled(peer, id).await;
                    Err(ServiceError::Cancelled { reason: None })
                }
            }
        };
        self.pending
            .spawn_on(REQUEST_SCOPE.scope(self.clone(), send), &self.runtime)
            .await
            .map_err(|_| ServiceError::TransportClosed)?
    }

    /// Include every wire request made by this operation, including MCP continuations.
    pub async fn scope<F: Future>(&self, operation: F) -> F::Output {
        REQUEST_SCOPE.scope(self.clone(), operation).await
    }

    /// Stop admitting requests and wait for the transport to finish writing their cancellations.
    pub async fn cancel_and_wait(&self) {
        self.cancellation.cancel();
        self.pending.close();
        self.pending.wait().await;
    }
}

/// A task can outlive the request that created it and be dropped outside REQUEST_SCOPE.
pub(crate) struct TaskCancellation(Option<oneshot::Sender<()>>);

impl TaskCancellation {
    pub(crate) fn register<F: Future<Output = ()> + Send + 'static>(
        send: impl FnOnce() -> F + Send + 'static,
    ) -> Self {
        let scope = RequestScope::for_task();
        // Register at acceptance so release waits for tasks/cancel even when the
        // caller stops polling. Send outside the now-cancelled request scope.
        let (dropped, on_drop) = oneshot::channel();
        scope.pending.spawn_on(
            async move {
                tokio::select! {
                    biased;
                    result = on_drop => if result.is_err() { return; },
                    () = scope.cancellation.cancelled() => {}
                }
                let _ = tokio::time::timeout(Duration::from_secs(/*secs*/ 5), send()).await;
            },
            &scope.runtime,
        );
        Self(Some(dropped))
    }

    pub(crate) fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for TaskCancellation {
    fn drop(&mut self) {
        if let Some(dropped) = self.0.take() {
            let _ = dropped.send(());
        }
    }
}

/// Whether dropping a caller's future should cancel its request on the peer.
#[derive(Clone, Copy)]
pub(crate) enum RequestCancellation {
    Disabled,
    OnDrop,
}

impl RequestCancellation {
    /// Send a request and tie its remote lifetime to the caller when requested.
    pub(crate) async fn send(
        self,
        peer: &Peer<RoleClient>,
        request: ClientRequest,
        options: PeerRequestOptions,
    ) -> Result<ServerResult, ServiceError> {
        self.send_with(peer, request, options, std::convert::identity)
            .await
    }

    pub(crate) async fn send_with<T: Send + 'static>(
        self,
        peer: &Peer<RoleClient>,
        request: ClientRequest,
        options: PeerRequestOptions,
        on_response: impl FnOnce(ServerResult) -> T + Send + 'static,
    ) -> Result<T, ServiceError> {
        if let Ok(scope) = REQUEST_SCOPE.try_with(Clone::clone) {
            return scope
                .send(peer.clone(), request, options, on_response)
                .await;
        }
        let handle = peer.send_request_with_option(request, options).await?;
        let mut cancellation = CancelOnDrop(match self {
            Self::Disabled => None,
            Self::OnDrop => Some((peer.clone(), handle.id.clone())),
        });
        let result = handle.await_response().await;
        cancellation.0 = None;
        result.map(on_response)
    }
}

struct CancelOnDrop(Option<(Peer<RoleClient>, RequestId)>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if let Some((peer, id)) = self.0.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn(notify_cancelled(peer, id));
        }
    }
}

async fn notify_cancelled(peer: Peer<RoleClient>, id: RequestId) {
    let _ = peer
        .notify_cancelled(CancelledNotificationParam::new(
            Some(id),
            Some("MCP request cancelled by caller".into()),
        ))
        .await;
}
