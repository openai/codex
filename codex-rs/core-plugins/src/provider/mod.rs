//! Plugin catalog listing interface and source inputs used to request snapshots.

use crate::ConfiguredMarketplaceListOutcome;
use crate::ExecutorPluginProviderError;
use crate::PluginCatalog;
use crate::PluginMarketplaceContext;
use crate::PluginsConfigInput;
use crate::PluginsManager;
use crate::ToolSuggestDiscoverablePlugin;
use crate::ToolSuggestPluginDiscoveryInput;
use crate::is_openai_curated_marketplace_name;
use crate::marketplace::MarketplaceError;
use crate::remote::REMOTE_GLOBAL_MARKETPLACE_NAME;
use crate::remote::RemoteMarketplaceSource;
use codex_exec_server::ExecutorCapabilityDiscoveryV2Snapshot;
use codex_login::CodexAuth;
use codex_mcp::McpResourceClient;
use codex_protocol::auth::AuthMode;
use codex_utils_absolute_path::AbsolutePathBuf;
use futures::future::BoxFuture;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use thiserror::Error;

mod composite;
mod local;
mod remote;

pub use composite::CompositePluginProvider;
pub use local::LocalMarketplaceProvider;
pub use remote::RemoteMarketplaceProvider;

/// Identifiers, MCP client, and executor inventories used to request one catalog snapshot.
#[derive(Clone, Debug)]
pub struct PluginListQuery {
    pub thread_id: String,
    /// Absent for explicit discovery before turn admission.
    pub turn_id: Option<String>,
    pub mcp_resources: Option<Arc<McpResourceClient>>,
    /// Already-acquired V2 inventories; empty for cloud listing.
    pub snapshots: Vec<ExecutorCapabilityDiscoveryV2Snapshot>,
}

/// Failure to list plugin metadata.
#[derive(Debug, Error)]
pub enum PluginProviderError {
    #[error(transparent)]
    Executor(#[from] ExecutorPluginProviderError),
    #[error("{0}")]
    Message(String),
}

pub type PluginProviderResult<T> = Result<T, PluginProviderError>;

pub type PluginProviderFuture<'a, T> =
    Pin<Box<dyn Future<Output = PluginProviderResult<T>> + Send + 'a>>;

/// Effective request settings for selecting marketplace sources before discovery.
#[derive(Clone, Copy, Default)]
pub struct MarketplaceQuery {
    pub remote_plugin_enabled: bool,
    pub auth_mode: Option<AuthMode>,
}

/// Lists plugin metadata. Snapshot-only implementations need not opt into marketplace
/// discovery. Only explicit host marketplace layers may access their backing stores.
///
/// Cloud providers implement `list`; executor listing is not yet supported.
/// Package access uses [`crate::ExecutorPluginProvider::resolve_bound`] directly.
pub trait PluginProvider: Send + Sync {
    /// Returns a snapshot without resolving packages or binding filesystems; on error, callers retain the previous snapshot.
    /// Providers set `is_partial` when listing omits entries; warnings are diagnostic only.
    fn list(&self, _query: PluginListQuery) -> PluginProviderFuture<'_, PluginCatalog> {
        Box::pin(async { Ok(PluginCatalog::default()) })
    }

    /// Select sources before any discovery I/O. Empty means no implicit host discovery.
    fn marketplace_sources(&self, _query: MarketplaceQuery) -> MarketplaceSources {
        MarketplaceSources {
            local: self.local_marketplaces(),
            remote: None,
        }
    }

    /// Select the host's local layer for operations independent of account catalog
    /// selection. Remote-only and snapshot providers never supply this layer.
    fn local_marketplaces(&self) -> Option<LocalMarketplaceProvider> {
        None
    }

    /// List configured marketplaces; account results are fetched separately by the host.
    fn list_marketplaces(
        &self,
        _manager: &PluginsManager,
        _context: &PluginMarketplaceContext,
        _sources: MarketplaceSources,
    ) -> Result<ConfiguredMarketplaceListOutcome, MarketplaceError> {
        Ok(ConfiguredMarketplaceListOutcome::default())
    }

    /// Include installed curated entries so the host can resolve cross-source conflicts.
    fn list_installed_plugins(
        &self,
        _manager: &PluginsManager,
        _context: &PluginMarketplaceContext,
        _sources: MarketplaceSources,
    ) -> Result<ConfiguredMarketplaceListOutcome, MarketplaceError> {
        Ok(ConfiguredMarketplaceListOutcome::default())
    }

    /// Return the configured candidates for a scoped plugin search.
    fn search_plugins(
        &self,
        _manager: &PluginsManager,
        _config: &PluginsConfigInput,
        _roots: &[AbsolutePathBuf],
        _sources: MarketplaceSources,
    ) -> Result<ConfiguredMarketplaceListOutcome, MarketplaceError> {
        Ok(ConfiguredMarketplaceListOutcome::default())
    }

    /// Return installable suggestions, not inventory from the thread snapshot.
    fn list_suggestions<'a>(
        &'a self,
        _manager: &'a PluginsManager,
        _input: &'a ToolSuggestPluginDiscoveryInput,
        _auth: Option<&'a CodexAuth>,
        _sources: MarketplaceSources,
    ) -> BoxFuture<'a, anyhow::Result<Vec<ToolSuggestDiscoverablePlugin>>> {
        Box::pin(async { Ok(vec![]) })
    }
}

/// A request can use either layer, both, or neither. Remote replaces only local curated results.
#[derive(Clone, Copy, Default)]
pub struct MarketplaceSources {
    local: Option<LocalMarketplaceProvider>,
    remote: Option<RemoteMarketplaceProvider>,
}

impl MarketplaceSources {
    pub fn remote_source(self) -> Option<RemoteMarketplaceSource> {
        self.remote.map(|_| RemoteMarketplaceSource::Global)
    }

    pub fn remote_marketplace(self) -> Option<&'static str> {
        self.remote.map(|_| REMOTE_GLOBAL_MARKETPLACE_NAME)
    }

    pub fn shadows_installed(self, name: &str) -> bool {
        match self.remote {
            Some(_) => is_openai_curated_marketplace_name(name),
            None => name == REMOTE_GLOBAL_MARKETPLACE_NAME,
        }
    }

    pub(crate) fn curated_sync(self) -> Option<LocalMarketplaceProvider> {
        self.local.filter(|_| self.remote.is_none())
    }
}
