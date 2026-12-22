//! Account-backed marketplace selection and suggestions from cached remote metadata.

use super::MarketplaceQuery;
use super::MarketplaceSources;
use super::PluginProvider;
use crate::PluginsManager;
use crate::ToolSuggestDiscoverablePlugin;
use crate::ToolSuggestPluginDiscoveryInput;
use crate::remote::InstalledPluginDisplayAssets;
use codex_app_server_protocol::PluginAvailability;
use codex_app_server_protocol::PluginInstallPolicy;
use codex_login::CodexAuth;
use codex_protocol::auth::AuthMode;
use futures::future::BoxFuture;
use std::collections::HashSet;

#[derive(Clone, Copy)]
pub struct RemoteMarketplaceProvider;

impl PluginProvider for RemoteMarketplaceProvider {
    fn marketplace_sources(&self, query: MarketplaceQuery) -> MarketplaceSources {
        MarketplaceSources {
            local: None,
            remote: Self::is_active(query).then_some(*self),
        }
    }

    fn list_suggestions<'a>(
        &'a self,
        manager: &'a PluginsManager,
        input: &'a ToolSuggestPluginDiscoveryInput,
        auth: Option<&'a CodexAuth>,
        sources: MarketplaceSources,
    ) -> BoxFuture<'a, anyhow::Result<Vec<ToolSuggestDiscoverablePlugin>>> {
        Box::pin(async move {
            let Some(marketplace) = sources.remote_marketplace() else {
                return Ok(vec![]);
            };
            Ok(self
                .suggestions(manager, input, auth, marketplace, sources)
                .await)
        })
    }
}

impl RemoteMarketplaceProvider {
    pub(crate) fn is_active(query: MarketplaceQuery) -> bool {
        query.remote_plugin_enabled && query.auth_mode.is_some_and(AuthMode::uses_codex_backend)
    }

    async fn suggestions(
        &self,
        manager: &PluginsManager,
        input: &ToolSuggestPluginDiscoveryInput,
        auth: Option<&CodexAuth>,
        marketplace: &str,
        sources: MarketplaceSources,
    ) -> Vec<ToolSuggestDiscoverablePlugin> {
        let Some(remote_installed_marketplaces) = manager
            .build_remote_installed_plugin_marketplaces_from_cache_with_display_assets(
                &[marketplace],
                InstalledPluginDisplayAssets::Skip,
            )
        else {
            return vec![];
        };
        let mut discoverable_plugins = vec![];
        let mut installed_app_connector_ids = input.loaded_plugin_app_connector_ids.clone();
        if sources.local.is_some() {
            installed_app_connector_ids.extend(
                manager
                    .plugins_for_config(&input.plugins)
                    .await
                    .capability_summaries()
                    .iter()
                    .flat_map(|plugin| plugin.app_connector_ids.iter())
                    .map(|connector_id| connector_id.0.clone()),
            );
        }
        let installed_remote_plugin_ids = remote_installed_marketplaces
            .iter()
            .flat_map(|marketplace| marketplace.plugins.iter())
            .map(|plugin| plugin.remote_plugin_id.clone())
            .collect::<HashSet<_>>();
        for plugin in
            manager.cached_global_remote_discoverable_plugins_for_config(&input.plugins, auth)
        {
            let matches_installed_app = plugin
                .app_ids
                .iter()
                .any(|app_id| installed_app_connector_ids.contains(app_id.as_str()));
            if installed_remote_plugin_ids.contains(&plugin.remote_plugin_id)
                || plugin.install_policy == PluginInstallPolicy::NotAvailable
                || plugin.availability == PluginAvailability::DisabledByAdmin
                || !input.should_suggest(
                    &plugin.config_id,
                    Some(&plugin.remote_plugin_id),
                    matches_installed_app,
                )
            {
                continue;
            }

            discoverable_plugins.push(ToolSuggestDiscoverablePlugin {
                id: plugin.config_id,
                remote_plugin_id: Some(plugin.remote_plugin_id),
                name: plugin.name,
                description: plugin.description,
                has_skills: plugin.has_skills,
                mcp_server_names: Vec::new(),
                app_connector_ids: plugin.app_ids,
            });
        }
        discoverable_plugins
    }
}
