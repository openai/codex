//! Controls which hosts the TUI’s shared HTTP client can reach, including redirects.
//! These rules apply to requests the TUI makes itself, such as fetching an Analytics
//! report. Network permissions for commands run by the agent are separate.
//!
//! We combine the client’s managed `application.network` rules with those returned
//! by the local daemon or remote app server via `configRequirements/read`. If either
//! side restricts access, only HTTPS or WSS requests to exact hosts allowed by every
//! active allowlist can proceed.
//!
//! A disconnect or account change revokes access until we can read the rules again.
//! An explicit null means no server restriction. A failed read or missing field
//! leaves requests blocked.

use super::*;
use codex_app_server_protocol::ApplicationNetworkRequirements;
use codex_app_server_protocol::NetworkDomainPermission;
use codex_config::ApplicationRequirementsToml;
use codex_config::NetworkDomainPermissionToml;
use codex_http_client::DestinationPolicy;
use codex_http_client::NetworkPolicyController;

/// A server can narrow the client's permitted destinations, never expand them.
#[derive(Clone)]
pub(crate) struct NetworkPolicy {
    controller: NetworkPolicyController,
    local: DestinationPolicy,
    read: Arc<tokio::sync::Semaphore>,
}

impl NetworkPolicy {
    pub(crate) fn new(rules: Option<&ApplicationRequirementsToml>) -> Self {
        Self {
            controller: NetworkPolicyController::default(),
            local: Self::local_destinations(rules),
            read: Arc::new(tokio::sync::Semaphore::new(1)),
        }
    }

    fn local_destinations(rules: Option<&ApplicationRequirementsToml>) -> DestinationPolicy {
        match rules.and_then(|rules| rules.network.as_ref()) {
            Some(rules) if rules.enabled => DestinationPolicy::Restricted {
                allowed_hosts: rules
                    .domains
                    .iter()
                    .filter(|&(_, permission)| *permission == NetworkDomainPermissionToml::Allow)
                    .map(|(host, _)| host.clone())
                    .collect(),
            },
            _ => DestinationPolicy::Unrestricted,
        }
    }

    pub(crate) fn policy(&self) -> codex_http_client::NetworkPolicy {
        self.controller.policy()
    }

    fn destinations(&self, response: serde_json::Value) -> Option<DestinationPolicy> {
        // A missing field on an older server is different from an explicit null.
        let mut value = &response;
        for key in ["requirements", "application", "network"] {
            value = value.get(key)?;
            if value.is_null() {
                return Some(self.local.clone());
            }
        }
        let mut server: ApplicationNetworkRequirements =
            serde_json::from_value(value.clone()).ok()?;
        if !server.enabled {
            return Some(self.local.clone());
        }
        if let DestinationPolicy::Restricted { allowed_hosts } = &self.local {
            server
                .domains
                .retain(|host, _| allowed_hosts.contains(host));
        }
        Some(DestinationPolicy::Restricted {
            allowed_hosts: server
                .domains
                .into_iter()
                .filter(|(_, permission)| *permission == NetworkDomainPermission::Allow)
                .map(|(host, _)| host)
                .collect(),
        })
    }

    pub(crate) fn refresh(
        &self,
        server: AppServerRequestHandle,
    ) -> impl Future<Output = ()> + use<> {
        let network = self.clone();
        let revision = self.policy().revision();
        async move {
            // An account update and routing completion can trigger overlapping reads.
            let Ok(_read) = network.read.acquire().await else {
                return;
            };
            let read = || {
                let request = server.request_typed::<serde_json::Value>(
                    ClientRequest::ConfigRequirementsRead {
                        request_id: RequestId::String(format!("tui-network-{}", Uuid::new_v4())),
                        params: None,
                    },
                );
                tokio::time::timeout(Duration::from_secs(5), request)
            };
            let mut result = read().await;
            // Retry once on timeout, internal error or overload. A missing policy is definitive.
            if result.is_err()
                || matches!(&result, Ok(Err(TypedRequestError::Server { source, .. })) if matches!(source.code, -32603 | -32001))
            {
                network.controller.unavailable(revision);
                tokio::time::sleep(Duration::from_millis(250)).await;
                if network.policy().revision() != revision {
                    return;
                }
                result = read().await;
            }
            if let Ok(Ok(response)) = result
                && let Some(destinations) = network.destinations(response)
            {
                network.controller.publish(revision, destinations);
            } else {
                network.controller.unavailable(revision);
                tracing::warn!("App server application network policy unavailable");
            }
        }
    }
}

impl AppServerSession {
    pub(crate) async fn update_local_network_policy(
        &mut self,
        rules: Option<&ApplicationRequirementsToml>,
    ) {
        let Some(network) = &mut self.network_policy else {
            return;
        };
        let local = NetworkPolicy::local_destinations(rules);
        if network.local != local {
            // Ignore pending pre-login reads and keep existing HTTP clients on this controller.
            network.policy().invalidate();
            network.local = local;
            network.refresh(self.request_handle.clone()).await;
        }
    }
}

#[cfg(test)]
#[path = "network_policy_tests.rs"]
mod tests;
