//! Read-only connection state; observing a server must not start it.

use std::collections::HashMap;

use codex_config::types::OAuthCredentialsStoreMode;
use codex_protocol::mcp::McpServerConnectionStatus;

use super::McpConnectionSet;
use super::McpServerConnection;
use crate::McpServerKey;

impl McpServerConnection {
    async fn status(&self) -> McpServerConnectionStatus {
        if self.startup_is_dormant() && !self.client.cancel_token.is_cancelled() {
            McpServerConnectionStatus::NotStarted
        } else {
            self.client.connection_status().await
        }
    }
}

impl McpConnectionSet {
    pub(crate) fn has_failed_startup_for_retry(&self) -> bool {
        self.servers.values().any(|view| {
            let client = &view.connection.client;
            // Apps manages its own reconnects. Leave pending handshakes alone.
            client.startup_reconnect.is_none()
                && !client.cancel_token.is_cancelled()
                && matches!(
                    client.client.peek(),
                    Some(Err(error @ super::StartupOutcomeError::Failed { .. }))
                        if !error.is_authentication_required()
                )
        })
    }

    /// The snapshot reader can await a startup the thread already requested.
    /// Leave deferred clients that haven't been requested alone.
    pub(crate) async fn has_reusable_status_catalog(
        &self,
        key: &McpServerKey,
        requested_store: OAuthCredentialsStoreMode,
    ) -> bool {
        let Some(view) = self.servers.get(key) else {
            return false;
        };
        let connection = &view.connection;
        connection
            .identity
            .as_ref()
            .is_some_and(|identity| identity.has_fixed_status_credentials(requested_store))
            && matches!(
                connection.status().await,
                McpServerConnectionStatus::Connected | McpServerConnectionStatus::Starting
            )
    }

    pub(crate) async fn connection_statuses(
        &self,
    ) -> HashMap<McpServerKey, McpServerConnectionStatus> {
        use McpServerConnectionStatus as Status;

        let mut statuses = self
            .disabled_servers
            .iter()
            .map(|name| (name.clone(), Status::Disabled))
            .collect::<HashMap<_, _>>();
        for (name, view) in &self.servers {
            statuses.insert(name.to_owned(), view.connection.status().await);
        }
        statuses
    }
}
