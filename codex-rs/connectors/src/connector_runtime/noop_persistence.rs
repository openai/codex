//! Persistence backend for in-memory-only catalogs.

use std::sync::Arc;

use codex_protocol::mcp::McpServerInfo;

use super::AppsCatalogLoad;
use super::AppsCatalogPersistence;
use super::AppsDiscoveryRevision;
use super::AppsMcpConfig;
use super::ConnectorRuntimeIdentity;
use super::ConnectorRuntimePayload;
use super::ConnectorRuntimeSnapshot;

/// Use this backend to disable catalog persistence entirely. The runtime entry
/// still keeps live snapshots in memory.
pub(super) struct NoopPersistence;

impl<T: ConnectorRuntimePayload> AppsCatalogPersistence<T> for NoopPersistence {
    fn load<'a>(
        &'a self,
        _identity: &'a ConnectorRuntimeIdentity,
        _mcp: Option<&'a AppsMcpConfig>,
        _revision: AppsDiscoveryRevision,
    ) -> AppsCatalogLoad<'a, T> {
        Box::pin(async move { None })
    }

    fn store(
        &self,
        _identity: &ConnectorRuntimeIdentity,
        _mcp: Option<&AppsMcpConfig>,
        _revision: AppsDiscoveryRevision,
        _server_info: &McpServerInfo,
        _snapshot: Arc<ConnectorRuntimeSnapshot<T>>,
    ) {
    }
}
