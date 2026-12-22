//! Configured and local curated marketplace discovery.

use super::MarketplaceQuery;
use super::MarketplaceSources;
use super::PluginProvider;
use crate::ConfiguredMarketplaceListOutcome;
use crate::PluginMarketplaceContext;
use crate::PluginsConfigInput;
use crate::PluginsManager;
use crate::ToolSuggestDiscoverablePlugin;
use crate::ToolSuggestPluginDiscoveryInput;
use crate::marketplace::MarketplaceError;
use crate::marketplace::MarketplacePluginInstallPolicy;
use anyhow::Context;
use codex_config::skill_config_rules_from_stack;
use codex_login::CodexAuth;
use codex_utils_absolute_path::AbsolutePathBuf;
use futures::future::BoxFuture;
use tracing::warn;

#[derive(Clone, Copy)]
pub struct LocalMarketplaceProvider;

impl PluginProvider for LocalMarketplaceProvider {
    fn marketplace_sources(&self, _query: MarketplaceQuery) -> MarketplaceSources {
        MarketplaceSources {
            local: Some(*self),
            remote: None,
        }
    }

    fn list_marketplaces(
        &self,
        manager: &PluginsManager,
        context: &PluginMarketplaceContext,
        sources: MarketplaceSources,
    ) -> Result<ConfiguredMarketplaceListOutcome, MarketplaceError> {
        manager.list_marketplaces_for_context(context, sources.remote.is_none())
    }

    fn list_installed_plugins(
        &self,
        manager: &PluginsManager,
        context: &PluginMarketplaceContext,
        _sources: MarketplaceSources,
    ) -> Result<ConfiguredMarketplaceListOutcome, MarketplaceError> {
        manager.list_marketplaces_for_context(context, /*include_openai_curated*/ true)
    }

    fn search_plugins(
        &self,
        manager: &PluginsManager,
        config: &PluginsConfigInput,
        roots: &[AbsolutePathBuf],
        sources: MarketplaceSources,
    ) -> Result<ConfiguredMarketplaceListOutcome, MarketplaceError> {
        manager.list_marketplaces_for_config(config, roots, sources.remote.is_none())
    }

    fn list_suggestions<'a>(
        &'a self,
        manager: &'a PluginsManager,
        input: &'a ToolSuggestPluginDiscoveryInput,
        _auth: Option<&'a CodexAuth>,
        sources: MarketplaceSources,
    ) -> BoxFuture<'a, anyhow::Result<Vec<ToolSuggestDiscoverablePlugin>>> {
        Box::pin(self.suggestions(manager, input, sources))
    }
}

impl LocalMarketplaceProvider {
    async fn suggestions(
        &self,
        manager: &PluginsManager,
        input: &ToolSuggestPluginDiscoveryInput,
        sources: MarketplaceSources,
    ) -> anyhow::Result<Vec<ToolSuggestDiscoverablePlugin>> {
        let marketplaces = self
            .search_plugins(manager, &input.plugins, &[], sources)
            .context("failed to list plugin marketplaces for tool suggestions")?
            .marketplaces;
        let mut discoverable_plugins = vec![];
        let skill_config_rules = skill_config_rules_from_stack(&input.plugins.config_layer_stack);

        for marketplace in marketplaces {
            let marketplace_name = marketplace.name;

            for plugin in marketplace.plugins {
                if plugin.installed
                    || plugin.policy.installation == MarketplacePluginInstallPolicy::NotAvailable
                    || !input.should_suggest(
                        &plugin.id, /*remote_id*/ None, /*matches_installed_app*/ false,
                    )
                {
                    continue;
                }

                let plugin_id = plugin.id.clone();
                match manager
                    .tool_suggest_metadata_for_marketplace_plugin(
                        &marketplace_name,
                        &plugin,
                        &skill_config_rules,
                    )
                    .await
                {
                    Ok(plugin) => {
                        discoverable_plugins.push(ToolSuggestDiscoverablePlugin {
                            id: plugin.config_name,
                            remote_plugin_id: None,
                            name: plugin.display_name,
                            description: plugin.description,
                            has_skills: plugin.has_skills,
                            mcp_server_names: plugin.mcp_server_names,
                            app_connector_ids: plugin
                                .app_connector_ids
                                .into_iter()
                                .map(|connector_id| connector_id.0)
                                .collect(),
                        });
                    }
                    Err(err) => {
                        warn!("failed to load discoverable plugin suggestion {plugin_id}: {err:#}")
                    }
                }
            }
        }
        Ok(discoverable_plugins)
    }
}
