//! Local marketplace discovery, plugin lookup, and cache refresh sources.

use super::MarketplaceSources;
use super::PluginProvider;
use crate::ConfiguredMarketplaceListOutcome;
use crate::PluginMarketplaceContext;
use crate::PluginsConfigInput;
use crate::PluginsManager;
use crate::ToolSuggestDiscoverablePlugin;
use crate::ToolSuggestPluginDiscoveryInput;
use crate::is_openai_curated_marketplace_name;
use crate::marketplace::MarketplaceError;
use crate::marketplace::MarketplacePluginInstallPolicy;
use crate::marketplace::MarketplacePluginSource;
use crate::marketplace::ResolvedMarketplacePlugin;
use crate::marketplace::find_installable_marketplace_plugin;
use crate::marketplace::find_marketplace_plugin;
use crate::marketplace::home_dir;
use crate::marketplace::list_marketplace_manifests;
use crate::marketplace_policy::MarketplacePolicy;
use anyhow::Context;
use codex_config::skill_config_rules_from_stack;
use codex_login::CodexAuth;
use codex_protocol::protocol::Product;
use codex_utils_absolute_path::AbsolutePathBuf;
use futures::future::BoxFuture;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::hash_map::Entry;
use std::slice::from_ref;
use tracing::warn;

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct LocalMarketplaceProvider;

impl PluginProvider for LocalMarketplaceProvider {
    fn local_marketplaces(&self) -> Option<LocalMarketplaceProvider> {
        Some(*self)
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
    pub(crate) fn resolve_plugin(
        self,
        path: &AbsolutePathBuf,
        name: &str,
    ) -> Result<ResolvedMarketplacePlugin, MarketplaceError> {
        find_marketplace_plugin(path, name)
    }

    pub(crate) fn resolve_installable_plugin(
        self,
        path: &AbsolutePathBuf,
        name: &str,
        product: Option<Product>,
    ) -> Result<ResolvedMarketplacePlugin, MarketplaceError> {
        find_installable_marketplace_plugin(path, name, product)
    }

    /// Read the current contents of the requested roots, including any Git upgrades.
    /// Take the source and fallback from the same entry without reopening the catalog.
    pub(crate) fn refresh_sources(
        self,
        roots: &[AbsolutePathBuf],
        configured: &HashSet<String>,
    ) -> HashMap<String, (MarketplacePluginSource, Option<String>)> {
        let mut sources = HashMap::new();
        list_marketplace_manifests(roots, /*home_dir*/ None, |path, manifest| {
            let (name, _, entries) = manifest.into_entries(path);
            if is_openai_curated_marketplace_name(&name) {
                return None;
            }
            for entry in entries {
                let key = entry.id.as_key();
                if !configured.contains(&key) {
                    continue;
                }
                let Entry::Vacant(slot) = sources.entry(key) else {
                    warn!(
                        plugin = entry.id.plugin_name,
                        marketplace = name,
                        "ignoring duplicate non-curated plugin entry during cache refresh"
                    );
                    continue;
                };
                slot.insert(entry.into_refresh_source());
            }
            Some(())
        });
        sources
    }

    pub(crate) async fn marketplace_default_plugin_ids(
        self,
        manager: &PluginsManager,
        config: &PluginsConfigInput,
        cwd: &AbsolutePathBuf,
        mut local: HashSet<String>,
    ) -> Vec<String> {
        let roots =
            manager.marketplace_roots(config, from_ref(cwd), /*include_openai_curated*/ true);
        let layers = config.config_layer_stack.clone();
        let codex_home = manager.codex_home().to_path_buf();
        tokio::task::spawn_blocking(move || {
            let policy = MarketplacePolicy::from_requirements(layers.requirements());
            let mut defaults = vec![];
            list_marketplace_manifests(&roots, home_dir().as_deref(), |path, manifest| {
                policy
                    .validate_install(&layers, codex_home.as_path(), path, &manifest.name)
                    .ok()?;
                for entry in manifest.into_entries(path).2 {
                    let id = entry.id.as_key();
                    if local.remove(&id)
                        && entry.policy.installation
                            == MarketplacePluginInstallPolicy::InstalledByDefault
                    {
                        defaults.push(id);
                    }
                }
                Some(())
            });
            defaults
        })
        .await
        .unwrap_or_else(|error| {
            warn!(%error, "could not classify local plugin defaults");
            vec![]
        })
    }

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
