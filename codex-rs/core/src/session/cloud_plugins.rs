//! Refreshes independent cloud catalogs concurrently, serialized with step preparation.

use super::Session;
use crate::McpRefreshReason;
use codex_extension_api::CloudCatalogRefreshInput;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::sync::MutexGuard;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

#[derive(Default)]
pub(super) struct CloudCatalogPreparation {
    /// Serializes catalog refreshes and snapshot capture.
    refresh_lock: Mutex<CatalogRefreshState>,
    /// A regular step or any refresh owns first discovery. Model warmup only takes a snapshot.
    discovery_started: AtomicBool,
    /// Requests resource invalidation on the next lock acquisition.
    /// Survives cancellation while waiting.
    refresh_pending: AtomicBool,
    prewarm_idle_ended: CancellationToken,
    refresh_shutdown: CancellationToken,
}

#[derive(Default)]
pub(crate) struct CatalogRefreshState {
    // Leave the check for the next catalog lock holder if discovery is cancelled.
    startup_retry_pending: bool,
}

#[tracing::instrument(
    name = "cloud_catalog.refresh.acquire_lock",
    skip_all,
    fields(acquired)
)]
async fn acquire_refresh_lock(
    lock: &Mutex<CatalogRefreshState>,
) -> MutexGuard<'_, CatalogRefreshState> {
    let guard = lock.lock().await;
    tracing::Span::current().record("acquired", true);
    guard
}

impl Session {
    pub(crate) fn end_cloud_plugin_prewarm_idle(&self) {
        self.cloud_catalog_preparation.prewarm_idle_ended.cancel();
    }

    pub(crate) fn cancel_cloud_catalog_refreshes(&self) {
        self.cloud_catalog_preparation.refresh_shutdown.cancel();
    }

    pub(super) fn mark_cloud_discovery_started(&self) {
        self.cloud_catalog_preparation
            .discovery_started
            .store(true, Ordering::Release);
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "catalog publication must remain serialized with step preparation"
    )]
    #[tracing::instrument(name = "cloud_catalog.ensure", skip_all)]
    pub(crate) async fn ensure_cloud_catalogs(self: &Arc<Self>) -> anyhow::Result<()> {
        let preparation = &self.cloud_catalog_preparation;
        let discover = async {
            let mut catalogs = acquire_refresh_lock(&preparation.refresh_lock).await;
            // A step or a newer refresh can win while startup waits for the lock.
            // Leave any pending invalidation for that refresh or the next snapshot.
            if preparation.discovery_started.swap(true, Ordering::AcqRel) {
                return Ok(());
            }
            self.refresh_locked_catalogs(&mut catalogs).await
        };
        tokio::select! {
            biased;
            _ = preparation.refresh_shutdown.cancelled() => Ok(()),
            result = discover => result,
        }
    }

    pub(crate) async fn refresh_cloud_plugins(self: &Arc<Self>) -> anyhow::Result<()> {
        tokio::select! {
            biased;
            _ = self.cloud_catalog_preparation.refresh_shutdown.cancelled() => Ok(()),
            result = self.refresh_catalogs(/*lookup_budget*/ None) => result,
        }
    }

    #[tracing::instrument(name = "cloud_catalog.prewarm", skip_all, fields(extended = false))]
    pub(crate) async fn prewarm_cloud_plugins_while_idle(
        self: &Arc<Self>,
        budget: Duration,
    ) -> anyhow::Result<()> {
        let deadline = Instant::now() + budget;
        let catalogs = &self.cloud_catalog_preparation;
        let mut refresh = pin!(self.refresh_catalogs(Some(budget)));
        tokio::select! {
            biased;
            _ = catalogs.refresh_shutdown.cancelled() => return Ok(()),
            _ = tokio::time::sleep_until(deadline) => {}
            result = &mut refresh => return result,
        }
        // Keep the original deadline after early admission. Only an idle thread
        // can keep polling the same refresh beyond that point.
        if !catalogs.prewarm_idle_ended.is_cancelled() {
            tracing::Span::current().record("extended", true);
        }
        tokio::select! {
            biased;
            _ = catalogs.refresh_shutdown.cancelled() => Ok(()),
            _ = catalogs.prewarm_idle_ended.cancelled() => Ok(()),
            result = &mut refresh => result,
        }
    }

    fn finish_catalog_startup(&self, catalogs: &mut CatalogRefreshState) {
        if std::mem::take(&mut catalogs.startup_retry_pending)
            && self.services.mcp_runtime.has_failed_startup_for_retry()
        {
            self.request_mcp_runtime_reprojection(McpRefreshReason::ServerStartupFailed);
        }
    }

    pub(crate) async fn lock_cloud_catalogs(&self) -> MutexGuard<'_, CatalogRefreshState> {
        let mut guard = self
            .cloud_catalog_preparation
            .refresh_lock
            .lock()
            .instrument(tracing::info_span!("cloud_catalog.step.acquire_lock"))
            .await;
        self.prepare_locked_catalogs(&mut guard);
        guard
    }

    #[tracing::instrument(name = "cloud_catalog.prepare_locked", skip_all)]
    fn prepare_locked_catalogs(&self, catalogs: &mut CatalogRefreshState) {
        self.finish_catalog_startup(catalogs);
        if self
            .cloud_catalog_preparation
            .refresh_pending
            .swap(false, Ordering::AcqRel)
        {
            self.services.mcp_runtime.invalidate_resource_caches();
        }
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "catalog publication must remain serialized with step preparation"
    )]
    #[tracing::instrument(name = "cloud_catalog.refresh", skip_all)]
    async fn refresh_catalogs(
        self: &Arc<Self>,
        lookup_budget: Option<Duration>,
    ) -> anyhow::Result<()> {
        self.mark_cloud_discovery_started();
        self.cloud_catalog_preparation
            .refresh_pending
            .store(true, Ordering::Release);
        let mut catalogs = acquire_refresh_lock(&self.cloud_catalog_preparation.refresh_lock).await;
        self.prepare_locked_catalogs(&mut catalogs);
        let refresh = self.refresh_locked_catalogs(&mut catalogs);
        if let Some(budget) = lookup_budget {
            tokio::time::timeout(budget, refresh).await?
        } else {
            refresh.await
        }
    }

    async fn refresh_locked_catalogs(
        self: &Arc<Self>,
        catalogs: &mut CatalogRefreshState,
    ) -> anyhow::Result<()> {
        catalogs.startup_retry_pending = true;
        self.refresh_mcp_if_dirty().await;
        let results = futures::future::join_all(
            self.services
                .extensions
                .turn_lifecycle_contributors()
                .iter()
                .map(|contributor| async move {
                    let outcome = contributor
                        .refresh_cloud_catalog(CloudCatalogRefreshInput {
                            session_store: &self.services.session_extension_data,
                            thread_store: &self.services.thread_extension_data,
                        })
                        .await;
                    // Queue the work before a slower sibling can time out the whole refresh.
                    if outcome.needs_mcp_refresh {
                        self.request_mcp_runtime_reprojection(
                            McpRefreshReason::ExtensionCatalogChanged,
                        );
                    }
                    outcome.result
                }),
        )
        .await;
        self.finish_catalog_startup(catalogs);
        let errors: Vec<_> = results.into_iter().filter_map(Result::err).collect();
        anyhow::ensure!(errors.is_empty(), "{}", errors.join("; "));
        Ok(())
    }
}
