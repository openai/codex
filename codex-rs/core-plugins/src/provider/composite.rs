//! Combine host layers in registration order and deduplicate suggestions by ID.

use super::LocalMarketplaceProvider;
use super::MarketplaceQuery;
use super::MarketplaceSources;
use super::PluginProvider;
use super::RemoteMarketplaceProvider;
use crate::ConfiguredMarketplaceListOutcome;
use crate::PluginMarketplaceContext;
use crate::PluginsConfigInput;
use crate::PluginsManager;
use crate::ToolSuggestDiscoverablePlugin;
use crate::ToolSuggestPluginDiscoveryInput;
use crate::marketplace::MarketplaceError;
use codex_login::CodexAuth;
use codex_utils_absolute_path::AbsolutePathBuf;
use futures::future::BoxFuture;
use std::collections::HashSet;
use std::sync::Arc;

/// Marketplace layers in host-defined order. An empty stack performs no discovery.
#[derive(Default)]
pub struct CompositePluginProvider {
    layers: Vec<Arc<dyn PluginProvider>>,
}

impl CompositePluginProvider {
    /// Use configured marketplaces alongside the account catalog when available.
    pub fn local_and_remote() -> Self {
        Self {
            layers: vec![
                Arc::new(LocalMarketplaceProvider),
                Arc::new(RemoteMarketplaceProvider),
            ],
        }
    }

    fn map_marketplaces<T>(
        &self,
        map: impl FnMut(&dyn PluginProvider) -> T,
    ) -> impl Iterator<Item = T> {
        self.layers.iter().map(Arc::as_ref).map(map)
    }
}

impl FromIterator<Self> for ConfiguredMarketplaceListOutcome {
    fn from_iter<I: IntoIterator<Item = Self>>(outcomes: I) -> Self {
        let mut outcomes = outcomes.into_iter();
        let Some(mut result) = outcomes.next() else {
            return Self::default();
        };
        for outcome in outcomes {
            result.marketplaces.extend(outcome.marketplaces);
            result.errors.extend(outcome.errors);
        }
        result
    }
}

impl PluginProvider for CompositePluginProvider {
    fn local_marketplaces(&self) -> Option<LocalMarketplaceProvider> {
        self.layers
            .iter()
            .find_map(|layer| layer.local_marketplaces())
    }

    fn marketplace_sources(&self, query: MarketplaceQuery) -> MarketplaceSources {
        let mut sources = MarketplaceSources::default();
        for next in self.map_marketplaces(|layer| layer.marketplace_sources(query)) {
            sources.local = sources.local.or(next.local);
            sources.remote = sources.remote.or(next.remote);
        }
        sources
    }

    fn list_marketplaces(
        &self,
        manager: &PluginsManager,
        context: &PluginMarketplaceContext,
        sources: MarketplaceSources,
    ) -> Result<ConfiguredMarketplaceListOutcome, MarketplaceError> {
        self.map_marketplaces(|layer| layer.list_marketplaces(manager, context, sources))
            .collect()
    }

    fn list_installed_plugins(
        &self,
        manager: &PluginsManager,
        context: &PluginMarketplaceContext,
        sources: MarketplaceSources,
    ) -> Result<ConfiguredMarketplaceListOutcome, MarketplaceError> {
        self.map_marketplaces(|layer| layer.list_installed_plugins(manager, context, sources))
            .collect()
    }

    fn search_plugins(
        &self,
        manager: &PluginsManager,
        config: &PluginsConfigInput,
        roots: &[AbsolutePathBuf],
        sources: MarketplaceSources,
    ) -> Result<ConfiguredMarketplaceListOutcome, MarketplaceError> {
        self.map_marketplaces(|layer| layer.search_plugins(manager, config, roots, sources))
            .collect()
    }

    fn list_suggestions<'a>(
        &'a self,
        manager: &'a PluginsManager,
        input: &'a ToolSuggestPluginDiscoveryInput,
        auth: Option<&'a CodexAuth>,
        sources: MarketplaceSources,
    ) -> BoxFuture<'a, anyhow::Result<Vec<ToolSuggestDiscoverablePlugin>>> {
        Box::pin(async move {
            let mut suggestions = vec![];
            let mut seen = HashSet::new();
            for layer in &self.layers {
                let plugins = layer
                    .list_suggestions(manager, input, auth, sources)
                    .await?;
                suggestions.extend(
                    plugins
                        .into_iter()
                        .filter(|plugin| seen.insert(plugin.id.clone())),
                );
            }
            suggestions.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
            Ok(suggestions)
        })
    }
}
