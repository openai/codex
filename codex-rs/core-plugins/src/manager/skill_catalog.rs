//! Project current catalog metadata onto the cached plugin inventory.
//! Only effective enablement settings and explicit distribution policy confer priority.

use super::PluginsConfigInput;
use super::PluginsManager;
use crate::LoadedPlugin;
use codex_app_server_protocol::PluginInstallPolicy;
use codex_config::ConfigLayerSource;
use codex_plugin::prompt_safe_plugin_description;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_plugins::PluginIndex;
use codex_utils_plugins::PluginMetadata;
use codex_utils_plugins::PluginPriority;
use std::collections::HashMap;
use std::collections::HashSet;

impl PluginsManager {
    pub(super) async fn load_plugin_index(
        &self,
        config: &PluginsConfigInput,
        loaded: &[LoadedPlugin],
        cwd: &AbsolutePathBuf,
    ) -> PluginIndex {
        let mut metadata = PluginIndex::default();
        let mut verified_bundles = HashMap::new();
        {
            let cache = self
                .remote_installed_plugins_cache
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if self.remote_installed_plugins_cache_matches_current_auth(&cache)
                && let Some(plugins) = cache.plugins.as_ref()
            {
                for plugin in plugins.iter().filter(|plugin| plugin.enabled) {
                    let local = format!("{}@{}", plugin.name, plugin.marketplace_name);
                    // The loader resolves remote IDs by name. A failed replacement can
                    // leave the previous bundle on disk under that same name.
                    if let Some(bundle) = &plugin.active_bundle
                        && bundle.remote_plugin_id.as_ref() == Some(&plugin.id)
                    {
                        verified_bundles
                            .insert(plugin.id.clone(), bundle.directory_version.clone());
                    }
                    metadata
                        .plugins
                        .entry(local)
                        .or_insert_with(|| PluginMetadata {
                            remote_id: Some(plugin.id.clone()),
                            description: prompt_safe_plugin_description(
                                plugin
                                    .interface
                                    .as_ref()
                                    .and_then(|interface| interface.short_description.as_deref()),
                            ),
                            priority: if plugin.install_policy
                                == PluginInstallPolicy::InstalledByDefault
                            {
                                PluginPriority::MarketplaceDefault
                            } else {
                                PluginPriority::User
                            },
                        });
                }
            }
        }
        let layers = &config.config_layer_stack;
        let origins = layers.origins_with_path_filter(|path| {
            matches!(path, [section, _, field] if section == "plugins" && field == "enabled")
        });
        let mut local = HashSet::new();
        for plugin in loaded.iter().filter(|plugin| plugin.is_active()) {
            let id = &plugin.config_name;
            let record = metadata.plugins.entry(id.clone()).or_default();
            // A stale remote cache entry must not lend a different installation its metadata.
            if record.remote_id != plugin.remote_plugin_id {
                *record = PluginMetadata {
                    remote_id: plugin.remote_plugin_id.clone(),
                    ..Default::default()
                };
            }
            let use_manifest = record.remote_id.as_ref().is_none_or(|id| {
                plugin
                    .root
                    .as_path()
                    .file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(|version| {
                        verified_bundles
                            .get(id)
                            .is_some_and(|installed| installed == version)
                    })
            });
            if use_manifest
                && let Some(description) =
                    prompt_safe_plugin_description(plugin.manifest_description.as_deref())
            {
                record.description = Some(description);
            }
            if PluginPriority::for_local_id(id) == PluginPriority::Bundled {
                record.priority = PluginPriority::Bundled;
            } else if origins
                .get(&format!("plugins.{id}.enabled"))
                .is_some_and(|origin| {
                    matches!(
                        origin.name,
                        ConfigLayerSource::PackagedDefaults { .. }
                            | ConfigLayerSource::System { .. }
                            | ConfigLayerSource::EnterpriseManaged { .. }
                            | ConfigLayerSource::Mdm { .. }
                            | ConfigLayerSource::LegacyManagedConfigTomlFromFile { .. }
                            | ConfigLayerSource::LegacyManagedConfigTomlFromMdm
                    )
                })
            {
                record.priority = PluginPriority::Managed;
            } else if record.remote_id.is_none() {
                local.insert(id.clone());
            }
        }
        if local.is_empty() {
            return metadata;
        }
        let Some(provider) = self.plugin_provider().local_marketplaces() else {
            return metadata;
        };
        let defaults = provider
            .marketplace_default_plugin_ids(self, config, cwd, local)
            .await;
        for id in defaults {
            if let Some(record) = metadata.plugins.get_mut(&id) {
                record.priority = PluginPriority::MarketplaceDefault;
            }
        }
        metadata
    }
}
