//! Refreshes cloud plugins explicitly or when their accepted auth/resource generation is stale.
//! Partial catalogs and warnings remain usable and retry with exponential backoff.
//! Complete and partial results replace the catalog; failed attempts retain same-auth fallback.
//! Native children may start their first lookup during turn startup. Core serializes
//! publication and step snapshots with its per-thread catalog lock.

use crate::PluginListQuery;
use crate::PluginsThreadState;
use crate::plugin_contributor::PluginContributor;
use codex_core::config::Config;
use codex_core_plugins::PluginCatalog;
use codex_core_plugins::PluginIdentity;
use codex_core_plugins::PluginProviderResult;
use codex_extension_api::CatalogRefreshBackoff;
use codex_extension_api::CatalogRefreshInput as StepCatalogRefreshInput;
use codex_extension_api::CloudCatalogRefreshInput;
use codex_extension_api::CloudCatalogRefreshOutcome;
use codex_extension_api::ConfigContributor;
use codex_extension_api::ExtensionData;
use codex_extension_api::ExtensionFuture;
use codex_extension_api::McpServerContribution;
use codex_extension_api::ThreadLifecycleContributor;
use codex_extension_api::ThreadStartInput;
use codex_extension_api::TurnAbortInput;
use codex_extension_api::TurnLifecycleContributor;
use codex_extension_api::TurnStartInput;
use codex_extension_api::TurnStartPhase;
use codex_extension_api::TurnStopInput;
use codex_mcp::CODEX_APPS_MCP_SERVER_NAME;
use codex_mcp::McpResourceClient;
use codex_mcp::McpResourceClientAuthKey;
use codex_mcp::McpResourceServerCacheKey;
use std::collections::HashSet;
use std::sync::Arc;
use tokio::task::JoinSet;
use tracing::Instrument;

const MAX_PROJECTED_CLOUD_PLUGINS: usize = 100;
pub(crate) const MAX_PLUGIN_DISPLAY_NAME_CHARS: usize = 64;
pub(crate) const MAX_CONNECTOR_IDS_PER_PLUGIN: usize = 64;

struct CloudPluginRefreshError {
    error: String,
    catalog_cleared: bool,
    /// Cooldown for the step caller to store after a current-generation failure.
    /// Superseded attempts return `None`, allowing the next step to retry immediately.
    retry_backoff: Option<CatalogRefreshBackoff>,
}

/// A child turn owns its initial Apps lookup until step preparation claims it.
/// Dropping an unclaimed lookup aborts the request.
struct CloudPluginPrewarm {
    auth: McpResourceClientAuthKey,
    resources: McpResourceServerCacheKey,
    request: JoinSet<PluginProviderResult<PluginCatalog>>,
}

impl CloudPluginPrewarm {
    async fn into_catalog(
        mut self,
        auth: Option<&McpResourceClientAuthKey>,
        resources: Option<&McpResourceServerCacheKey>,
    ) -> Option<PluginCatalog> {
        if auth != Some(&self.auth) || resources != Some(&self.resources) {
            return None;
        }
        self.request.join_next().await?.ok()?.ok()
    }
}

fn cloud_catalog_query(
    input: CloudCatalogRefreshInput<'_>,
    turn_id: Option<&str>,
) -> PluginListQuery {
    PluginListQuery {
        thread_id: input.thread_store.level_id().to_string(),
        turn_id: turn_id.map(str::to_owned),
        mcp_resources: input.session_store.get::<McpResourceClient>(),
        snapshots: Vec::new(),
    }
}

impl PluginContributor {
    /// Returns whether publishing or clearing a catalog requires MCP reprojection.
    #[tracing::instrument(name = "plugins.cloud.refresh_cloud_catalog", level = "info", skip_all)]
    async fn discover_cloud_catalog(
        &self,
        state: &PluginsThreadState,
        query: PluginListQuery,
        prewarm: Option<CloudPluginPrewarm>,
    ) -> Result<bool, CloudPluginRefreshError> {
        let Some(provider) = &self.providers.cloud else {
            return Ok(false);
        };
        let (auth_cache_key, resource_cache_key, catalog_cleared, prewarm) = {
            let mut state = state.contributor_state();
            if !state.plugins_enabled {
                return Ok(false);
            }
            let prewarm = prewarm.filter(|_| state.can_prewarm_initial_catalog);
            state.can_prewarm_initial_catalog = false;
            let resource_cache_key = query
                .mcp_resources
                .as_ref()
                .and_then(|client| client.server_cache_key(CODEX_APPS_MCP_SERVER_NAME));
            let previous_catalog_auth = state
                .cloud_generation
                .as_ref()
                .filter(|generation| generation.catalog.is_some())
                .map(|generation| generation.auth_cache_key.clone());
            let auth_cache_key =
                state.prepare_cloud_generation(query.mcp_resources.as_deref().cloned());
            let catalog_cleared =
                previous_catalog_auth.is_some_and(|previous| previous != auth_cache_key);
            (auth_cache_key, resource_cache_key, catalog_cleared, prewarm)
        };
        let prewarmed_catalog = match prewarm {
            Some(prewarm) => {
                prewarm
                    .into_catalog(auth_cache_key.as_ref(), resource_cache_key.as_ref())
                    .await
            }
            None => None,
        };
        let result = match prewarmed_catalog {
            Some(catalog) => Ok(catalog),
            None => provider.list(query).await,
        };
        let mut state = state.contributor_state();
        match result {
            Ok(catalog) => {
                let needs_retry = catalog.is_partial || !catalog.warnings.is_empty();
                let published = state.publish_cloud_catalog(
                    auth_cache_key.as_ref(),
                    resource_cache_key.clone(),
                    catalog,
                );
                if published {
                    state.cloud_retry = if needs_retry {
                        Some(CatalogRefreshBackoff::after_failure(
                            auth_cache_key,
                            resource_cache_key,
                            state.cloud_retry.as_ref(),
                        ))
                    } else {
                        None
                    };
                } else {
                    tracing::debug!(
                        "cloud plugin discovery finished after auth or resources changed"
                    );
                    return Err(CloudPluginRefreshError {
                        error: "cloud plugin discovery was superseded".to_string(),
                        catalog_cleared,
                        retry_backoff: None,
                    });
                }
            }
            Err(error) => {
                let retry_backoff = state
                    .cloud_generation
                    .as_ref()
                    .filter(|generation| {
                        generation.auth_cache_key == auth_cache_key
                            && generation.is_auth_current()
                            && generation.current_resource_cache_key() == resource_cache_key
                    })
                    .map(|_| {
                        CatalogRefreshBackoff::after_failure(
                            auth_cache_key,
                            resource_cache_key,
                            state.cloud_retry.as_ref(),
                        )
                    });
                tracing::warn!("cloud plugin discovery failed");
                return Err(CloudPluginRefreshError {
                    error: error.to_string(),
                    catalog_cleared,
                    retry_backoff,
                });
            }
        }
        Ok(true)
    }
}

impl ThreadLifecycleContributor<Config> for PluginContributor {
    fn on_thread_start<'a>(
        &'a self,
        input: ThreadStartInput<'a, Config>,
    ) -> ExtensionFuture<'a, ()> {
        Box::pin(async move {
            let state = input.thread_store.get_or_init(PluginsThreadState::default);
            {
                let mut state = state.contributor_state();
                state.plugins_enabled = self.providers.cloud_enabled(input.config);
                state.can_prewarm_initial_catalog =
                    state.plugins_enabled && input.session_source.parent_thread_id().is_some();
                state.extension_metrics = input.extension_metrics;
            }
            if let Some(resources) = &input.mcp_resource_client {
                input.session_store.insert(resources.as_ref().clone());
            }
        })
    }
}

impl ConfigContributor<Config> for PluginContributor {
    fn on_config_changed(
        &self,
        _session_store: &ExtensionData,
        thread_store: &ExtensionData,
        _previous_config: &Config,
        new_config: &Config,
    ) {
        let plugins_enabled = self.providers.cloud_enabled(new_config);
        let state = thread_store.get_or_init(PluginsThreadState::default);
        let mut state = state.contributor_state();
        if state.plugins_enabled != plugins_enabled {
            state.cloud_retry = None;
        }
        state.plugins_enabled = plugins_enabled;
        if !plugins_enabled {
            state.can_prewarm_initial_catalog = false;
            state.cloud_generation = None;
            state.cloud_retry = None;
        }
    }
}

impl TurnLifecycleContributor for PluginContributor {
    fn turn_start_phase(&self, _thread_store: &ExtensionData) -> TurnStartPhase {
        TurnStartPhase::RegularTaskStart
    }

    fn on_turn_start<'a>(&'a self, input: TurnStartInput<'a>) -> ExtensionFuture<'a, ()> {
        Box::pin(async move {
            let Some(provider) = &self.providers.cloud else {
                return;
            };
            let Some(state) = input.thread_store.get::<PluginsThreadState>() else {
                return;
            };
            if !state.contributor_state().can_prewarm_initial_catalog {
                return;
            }
            let query = cloud_catalog_query(
                CloudCatalogRefreshInput {
                    session_store: input.session_store,
                    thread_store: input.thread_store,
                },
                Some(input.turn_id),
            );
            let Some(client) = &query.mcp_resources else {
                return;
            };
            let Some(resources) = client.server_cache_key(CODEX_APPS_MCP_SERVER_NAME) else {
                return;
            };
            let auth = client.auth_cache_key_for_server(CODEX_APPS_MCP_SERVER_NAME);
            let provider = Arc::clone(provider);
            let mut request = JoinSet::new();
            let span = tracing::info_span!("plugins.cloud.initial_lookup", turn.id = input.turn_id)
                .or_current();
            request.spawn(async move { provider.list(query).await }.instrument(span));
            input.turn_store.insert(CloudPluginPrewarm {
                auth,
                resources,
                request,
            });
        })
    }

    fn on_turn_stop<'a>(&'a self, input: TurnStopInput<'a>) -> ExtensionFuture<'a, ()> {
        Box::pin(async move {
            input.turn_store.remove::<CloudPluginPrewarm>();
        })
    }

    fn on_turn_abort<'a>(&'a self, input: TurnAbortInput<'a>) -> ExtensionFuture<'a, ()> {
        Box::pin(async move {
            input.turn_store.remove::<CloudPluginPrewarm>();
        })
    }

    fn refresh_catalog_for_step<'a>(
        &'a self,
        input: StepCatalogRefreshInput<'a>,
    ) -> ExtensionFuture<'a, bool> {
        Box::pin(async move {
            let Some(state) = input.thread_store.get::<PluginsThreadState>() else {
                return false;
            };
            let query = cloud_catalog_query(input.into(), Some(input.turn_id));
            let prewarm = input
                .turn_store
                .remove::<CloudPluginPrewarm>()
                .and_then(Arc::into_inner);
            {
                let mut state = state.contributor_state();
                let auth = query
                    .mcp_resources
                    .as_ref()
                    .map(|client| client.auth_cache_key_for_server(CODEX_APPS_MCP_SERVER_NAME));
                let resources = query
                    .mcp_resources
                    .as_ref()
                    .and_then(|client| client.server_cache_key(CODEX_APPS_MCP_SERVER_NAME));
                if let Some(generation) = &state.cloud_generation
                    && generation
                        .catalog
                        .as_ref()
                        .is_some_and(|catalog| !catalog.is_partial && catalog.warnings.is_empty())
                    && generation.auth_cache_key == auth
                    && generation.is_auth_current()
                    && generation.resource_cache_key == resources
                {
                    state.cloud_retry = None;
                    return false;
                }
                if state
                    .cloud_retry
                    .as_ref()
                    .is_some_and(|retry| retry.is_pending(auth.as_ref(), resources.as_ref()))
                {
                    return false;
                }
            }
            match self.discover_cloud_catalog(&state, query, prewarm).await {
                Ok(changed) => changed,
                Err(failure) => {
                    if let Some(retry_backoff) = failure.retry_backoff {
                        state.contributor_state().cloud_retry = Some(retry_backoff);
                    }
                    failure.catalog_cleared
                }
            }
        })
    }

    fn refresh_cloud_catalog<'a>(
        &'a self,
        input: CloudCatalogRefreshInput<'a>,
    ) -> ExtensionFuture<'a, CloudCatalogRefreshOutcome> {
        Box::pin(async move {
            let Some(state) = input.thread_store.get::<PluginsThreadState>() else {
                return CloudCatalogRefreshOutcome::UNCHANGED;
            };
            // A failed explicit attempt gets an immediate retry on the next step.
            state.contributor_state().cloud_retry = None;
            match self
                .discover_cloud_catalog(
                    &state,
                    cloud_catalog_query(input, /*turn_id*/ None),
                    /*prewarm*/ None,
                )
                .await
            {
                Ok(needs_mcp_refresh) => CloudCatalogRefreshOutcome {
                    result: Ok(()),
                    needs_mcp_refresh,
                },
                Err(failure) => CloudCatalogRefreshOutcome {
                    result: Err(failure.error),
                    needs_mcp_refresh: failure.catalog_cleared,
                },
            }
        })
    }
}

/// Cloud packages contribute Apps attribution, never executor MCP declarations.
pub(crate) fn hosted_plugin_connectors(catalog: &PluginCatalog) -> Vec<McpServerContribution> {
    catalog
        .entries
        .iter()
        .filter(|entry| entry.enabled)
        .filter_map(|entry| {
            let PluginIdentity::Remote { remote_plugin_id } = &entry.id else {
                return None;
            };
            let mut seen_connector_ids = HashSet::new();
            Some(McpServerContribution::HostedPluginConnectors {
                plugin_id: remote_plugin_id.clone(),
                plugin_display_name: entry
                    .display_name
                    .chars()
                    .take(MAX_PLUGIN_DISPLAY_NAME_CHARS)
                    .collect(),
                connector_ids: entry
                    .connector_ids
                    .iter()
                    .filter(|connector_id| seen_connector_ids.insert((*connector_id).clone()))
                    .take(MAX_CONNECTOR_IDS_PER_PLUGIN)
                    .cloned()
                    .collect(),
            })
        })
        .take(MAX_PROJECTED_CLOUD_PLUGINS)
        .collect()
}

#[cfg(test)]
#[path = "cloud_plugin_tests.rs"]
mod tests;
