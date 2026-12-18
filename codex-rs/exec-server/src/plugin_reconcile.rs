//! Reconcile only on request using the executor's own service configuration and account.
use crate::account_auth::ReloadingChatgptAuthProvider;
use codex_plugin_materialization::reconcile::BundleSelection;
use codex_plugin_materialization::reconcile::PrepareError;
use codex_plugin_materialization::reconcile::PreparedReconcile;
use codex_plugin_materialization::remote::RemotePluginServiceConfig;
use codex_plugin_materialization::store::RemoteCacheGate;
use std::path::PathBuf;
use std::sync::Arc;

/// Trusted executor configuration. The RPC cannot choose an account, URL or installation root.
pub struct ExecutorPluginConfig {
    client: RemotePluginServiceConfig,
    writers: Arc<RemoteCacheGate>,
    pub(crate) owner: Arc<ReloadingChatgptAuthProvider>,
}

impl ExecutorPluginConfig {
    pub fn new(
        client: RemotePluginServiceConfig,
        codex_home: PathBuf,
        owner: Arc<ReloadingChatgptAuthProvider>,
    ) -> Self {
        Self {
            client,
            writers: RemoteCacheGate::new(codex_home),
            owner,
        }
    }

    pub(crate) async fn prepare(&self) -> Result<PreparedReconcile, &'static str> {
        let writer = self
            .writers
            .acquire()
            .await
            .map_err(|_| "executor plugin cache unavailable")?;
        let auth = self
            .owner
            .account_auth()
            .await
            .map_err(|_| "executor plugin account changed or is unavailable")?;
        PreparedReconcile::prepare(
            writer,
            &self.client,
            &auth,
            BundleSelection::RequiresExecutor,
        )
        .await
        .map_err(|err| {
            let category = match err {
                PrepareError::Catalog(_) => "inventory",
                PrepareError::Store(_) => "cache",
            };
            tracing::warn!(category, "executor plugin preparation failed");
            "failed to reconcile executor plugins"
        })
    }
}
