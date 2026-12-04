//! Persistence for the initial Apps catalog and accepted live listings.

use std::pin::Pin;
use std::sync::Arc;

use codex_config::McpServerConfig;
use codex_protocol::mcp::McpServerInfo;

use super::ConnectorRuntimeIdentity;
use super::ConnectorRuntimePayload;
use super::ConnectorRuntimeSnapshot;

/// Effective settings for the built-in Apps MCP server.
pub struct AppsMcpConfig {
    pub server: McpServerConfig,
    /// Core's discovery settings, including protocol, capabilities and catalog limit.
    pub client_scope: String,
}

/// Identifies the discovery inputs at the start of an initial read or live listing.
#[derive(Clone, Copy, Default, Eq, PartialEq)]
pub struct AppsDiscoveryRevision(pub [u8; 32]);

pub type AppsCatalogLoad<'a, T> =
    Pin<Box<dyn Future<Output = Option<ConnectorRuntimeSnapshot<T>>> + Send + 'a>>;

/// One persistence backend for the lifetime of the runtime. Account-wide entries
/// pass the identity alone. Connection-specific entries also pass their MCP config.
pub trait AppsCatalogPersistence<T: ConnectorRuntimePayload>: Send + Sync {
    /// Capture the current discovery inputs. None skips persistence for this operation.
    /// A backend with a fixed destination can use the default revision.
    fn discovery_revision(
        &self,
        _identity: &ConnectorRuntimeIdentity,
        _mcp: Option<&AppsMcpConfig>,
    ) -> Option<AppsDiscoveryRevision> {
        Some(AppsDiscoveryRevision::default())
    }

    /// Called once at entry creation, before MCP startup. A backend can start a
    /// bounded read here and owns its lifetime, including when live discovery
    /// finishes before anyone calls load.
    fn prefetch(
        &self,
        _identity: &ConnectorRuntimeIdentity,
        _mcp: Option<&AppsMcpConfig>,
        _revision: AppsDiscoveryRevision,
    ) {
    }

    /// Return the initial snapshot, joining any prefetch for these inputs.
    /// Readers of an entry share one load and its result (including a miss)
    /// until a live listing replaces it or the entry opts out of caching.
    fn load<'a>(
        &'a self,
        identity: &'a ConnectorRuntimeIdentity,
        mcp: Option<&'a AppsMcpConfig>,
        revision: AppsDiscoveryRevision,
    ) -> AppsCatalogLoad<'a, T>;

    /// Read server info at client construction, independently of the tool snapshot.
    /// MCP status uses this value while startup is pending or after it fails.
    fn load_server_info(
        &self,
        _identity: &ConnectorRuntimeIdentity,
        _mcp: Option<&AppsMcpConfig>,
    ) -> Option<McpServerInfo> {
        None
    }

    /// Use the revision captured before tools/list to identify the destination.
    /// Core submits writes in publication order under a lock, so enqueue remote I/O.
    fn store(
        &self,
        identity: &ConnectorRuntimeIdentity,
        mcp: Option<&AppsMcpConfig>,
        revision: AppsDiscoveryRevision,
        server_info: &McpServerInfo,
        snapshot: Arc<ConnectorRuntimeSnapshot<T>>,
    );
}
