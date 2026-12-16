//! Resolves refreshable MCP inputs and operational controls without rebuilding session configuration.
//! Existing sessions refresh ordinary MCP state without gaining enterprise authority.
//! Validate the retained backend after applying the refreshable requirements.

use crate::config::Config;
use crate::config::ManagedFeatures;
use crate::config::ProjectLayers;
use crate::config::constrain_mcp_servers;
use crate::config::resolve_tool_suggest_config_from_layer_stack;
use codex_config::McpServerAuth;
use codex_config::McpServerConfig;
use codex_features::Feature;
use codex_features::FeatureConfigSource;
use codex_features::FeatureOverrides;
use codex_features::Features;
use codex_features::FeaturesToml;
use serde::Deserialize;
use std::collections::HashMap;

#[cfg(test)]
#[path = "runtime_refresh_tests.rs"]
mod tests;

#[derive(Clone, Copy)]
pub(crate) enum RuntimeConfigRefresh {
    User,
    Mcp,
    UserFiles,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct McpRefreshToml {
    features: Option<FeaturesToml>,
    plugins: codex_config::types::PluginsConfigToml,
    #[serde(rename = "apps")]
    _apps: Option<codex_config::types::AppsConfigToml>,
}

impl Config {
    pub(crate) fn resolve_runtime_refresh(
        &self,
        incoming: &Self,
        scope: RuntimeConfigRefresh,
    ) -> std::io::Result<Self> {
        let mut layers = match scope {
            RuntimeConfigRefresh::User | RuntimeConfigRefresh::UserFiles => self
                .config_layer_stack
                .with_user_layer_from(&incoming.config_layer_stack),
            RuntimeConfigRefresh::Mcp => self
                .config_layer_stack
                .rebuild_preserving_session(&incoming.config_layer_stack, ProjectLayers::Refreshed)?
                .with_user_layer_from(&self.config_layer_stack),
        };
        if matches!(scope, RuntimeConfigRefresh::Mcp) {
            layers.retain_guardian_threshold_inputs_from(&self.config_layer_stack);
            let session_override = |key: &str| {
                incoming
                    .config_layer_stack
                    .layers_low_to_high()
                    .filter(|layer| layer.name == codex_config::ConfigLayerSource::SessionFlags)
                    .filter_map(|layer| layer.config.get(key).cloned())
                    .reduce(|mut value, overlay| {
                        codex_config::merge_toml_values(&mut value, &overlay);
                        value
                    })
            };
            if let Some(plugins) = session_override("plugins") {
                layers = layers.with_session_plugins(plugins)?;
            }
            if let Some(apps) = session_override("apps") {
                layers = layers.with_session_apps(apps)?;
            }
        }
        // User refreshes retain the session's managed configuration.
        layers.ensure_config_server_applied()?;
        let cfg: McpRefreshToml = layers
            .effective_config()
            .try_into()
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
        let mut configured_features = Features::from_sources(
            FeatureConfigSource {
                features: cfg.features.as_ref(),
                ..Default::default()
            },
            FeatureConfigSource::default(),
            FeatureOverrides::default(),
        );
        // These operational controls accept host defaults beneath explicit layer values.
        // Enterprise opt-in always comes from trusted layers instead.
        for feature in [
            Feature::McpConnectionSharing,
            Feature::McpSharedReplCwd,
            Feature::McpLazyStdioStartup,
            Feature::SecretAuthStorage,
            Feature::McpOAuthRefreshCoordination,
            Feature::DaybreakProgramPropagation,
        ] {
            if matches!(scope, RuntimeConfigRefresh::UserFiles) {
                let explicitly_configured = cfg.features.as_ref().is_some_and(|features| {
                    features
                        .entries()
                        .keys()
                        .any(|key| codex_features::feature_for_key(key) == Some(feature))
                });
                if !explicitly_configured
                    && let Some(enabled) = self.runtime_feature_defaults.get(&feature)
                {
                    configured_features.set_enabled(feature, *enabled);
                }
            } else {
                // A publication wait may have allowed a newer host/user override.
                configured_features.set_enabled(feature, incoming.features.enabled(feature));
            }
        }
        let features = ManagedFeatures::from_configured_with_policy(
            configured_features,
            layers.requirements().feature_requirements.clone(),
            &mut Vec::new(),
            self.features.feature_policy(),
        )?;
        let is_enterprise = |server: &McpServerConfig| {
            matches!(server.auth, McpServerAuth::EmaAuth) || server.ema_registration().is_some()
        };
        // Refresh ordinary servers from the complete host-owned set. Keep EMA
        // admission pinned, while applying current tool restrictions and approvals.
        let mut servers: HashMap<_, _> = incoming
            .mcp_servers
            .get()
            .iter()
            .filter(|(name, server)| {
                !is_enterprise(server)
                    && !self.mcp_servers.get().get(*name).is_some_and(is_enterprise)
            })
            .map(|(name, server)| (name.clone(), server.clone()))
            .collect();
        servers.extend(
            self.mcp_servers
                .get()
                .iter()
                .filter(|(_, server)| is_enterprise(server))
                .map(|(name, server)| {
                    let mut server = server.clone();
                    if let Some(incoming) = incoming.mcp_servers.get().get(name) {
                        server.enabled_tools.clone_from(&incoming.enabled_tools);
                        server.disabled_tools.clone_from(&incoming.disabled_tools);
                        server.omit_tools_from.clone_from(&incoming.omit_tools_from);
                        server.default_tools_approval_mode = incoming.default_tools_approval_mode;
                        server.tools.clone_from(&incoming.tools);
                    }
                    (name.clone(), server)
                }),
        );
        let mut config = self.clone();
        if !matches!(scope, RuntimeConfigRefresh::UserFiles) {
            config.runtime_feature_defaults = incoming.runtime_feature_defaults.clone();
            config.mcp_optional_startup_grace = incoming.mcp_optional_startup_grace;
            config.mcp_oauth_credentials_store_mode = incoming.mcp_oauth_credentials_store_mode;
        }
        config
            .features
            .refresh_mcp_features(&features)
            .map_err(std::io::Error::other)?;
        if matches!(scope, RuntimeConfigRefresh::UserFiles) {
            config
                .features
                .set_enabled(
                    Feature::DaybreakProgramPropagation,
                    features.enabled(Feature::DaybreakProgramPropagation),
                )
                .map_err(std::io::Error::other)?;
        }
        config.mcp_servers =
            constrain_mcp_servers(servers, layers.requirements().mcp_servers.as_ref())
                .map_err(std::io::Error::other)?;
        // A missing profile also carries the host's fail-closed load result.
        let enterprise_retired = incoming.mcp_enterprise_managed_auth.is_none()
            || !incoming.features.enabled(Feature::UseXaa)
            || (self
                .mcp_servers
                .get()
                .values()
                .any(|server| is_enterprise(server) && server.enabled)
                && incoming.mcp_enterprise_managed_auth != self.mcp_enterprise_managed_auth)
            || self.mcp_servers.get().iter().any(|(name, server)| {
                is_enterprise(server)
                    && server.enabled
                    && !incoming
                        .mcp_servers
                        .get()
                        .get(name)
                        .is_some_and(|incoming| {
                            incoming.enabled
                                && incoming.auth == server.auth
                                && incoming.transport == server.transport
                                && incoming.oauth_resource == server.oauth_resource
                                && incoming.oauth == server.oauth
                                && incoming.scopes == server.scopes
                                && incoming.environment_id == server.environment_id
                                && incoming.ema_registration() == server.ema_registration()
                        })
            })
            || self.mcp_servers.get().iter().any(|(name, server)| {
                is_enterprise(server)
                    && server.enabled
                    && !config
                        .mcp_servers
                        .get()
                        .get(name)
                        .is_some_and(|server| server.enabled)
            });
        if matches!(scope, RuntimeConfigRefresh::User) {
            config.active_project = incoming.active_project.clone();
        }
        if !matches!(scope, RuntimeConfigRefresh::Mcp) {
            config.tool_suggest = resolve_tool_suggest_config_from_layer_stack(&layers);
        }
        config.config_layer_stack = layers
            .with_mcp_ema_cancellation(self.config_layer_stack.mcp_ema_cancellation().clone());
        // Startup and publication assign a revision when Guardian owns the policy.
        if matches!(scope, RuntimeConfigRefresh::Mcp) && self.guardian_policy_revision != 0 {
            config
                .config_layer_stack
                .retain_guardian_policy_from(&self.config_layer_stack);
        }
        config.plugins = cfg.plugins;
        if enterprise_retired {
            config.disable_mcp_enterprise_auth();
        }
        config.validate_windows_mxc_requirement()?;
        Ok(config)
    }

    pub(crate) fn retain_guardian_policy_from(&mut self, current: &Self) {
        self.config_layer_stack
            .retain_guardian_policy_from(&current.config_layer_stack);
        self.guardian_policy_config
            .clone_from(&current.guardian_policy_config);
        self.guardian_extra_policy
            .clone_from(&current.guardian_extra_policy);
        self.guardian_policy_revision = current.guardian_policy_revision;
        self.requested_approvals_reviewer = current.requested_approvals_reviewer;
        self.approvals_reviewer = current.approvals_reviewer;
    }

    /// Disables enterprise MCP authorization while preserving unrelated MCP servers.
    pub fn disable_mcp_enterprise_auth(&mut self) {
        self.mcp_enterprise_managed_auth = None;
        let mut servers = self.mcp_servers.get().clone();
        for server in servers.values_mut() {
            if matches!(server.auth, McpServerAuth::EmaAuth) || server.ema_registration().is_some()
            {
                server.enabled = false;
                if let Some(oauth) = &mut server.oauth {
                    oauth.ema_registration = None;
                }
            }
        }
        if self.mcp_servers.set(servers).is_err() {
            tracing::warn!("failed to clear disabled enterprise registrations");
        }
    }
}
