use super::RemoteInstalledPlugin;
use super::RemotePluginCapabilities;
use super::RemotePluginCatalogError;
use super::RemotePluginScope;
use super::RemotePluginServiceConfig;
use super::RemotePluginShareDiscoverability;
use super::ensure_chatgpt_auth;
use crate::store::PLUGINS_CACHE_DIR;
use crate::store::PluginStoreError;
use crate::store::RemoteCacheGate;
use crate::store::RemoteCacheWriter;
use codex_config::types::PluginsConfigToml;
use codex_login::CodexAuth;
use codex_plugin::PluginId;
use codex_plugin_materialization::reconcile::BundleSelection;
use codex_plugin_materialization::reconcile::PrepareError;
use codex_plugin_materialization::reconcile::PreparedReconcile;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::Weak;
use tracing::warn;

static REMOTE_INSTALLED_PLUGIN_BUNDLE_SYNC_GATES: OnceLock<
    Mutex<HashMap<PathBuf, Weak<RemoteCacheGate>>>,
> = OnceLock::new();
static REMOTE_PLUGIN_CACHE_MUTATIONS_IN_FLIGHT: OnceLock<
    Mutex<HashMap<RemotePluginCacheMutationKey, usize>>,
> = OnceLock::new();

/// A newly installed bundle or an executor install checked against a fresh download.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemotePluginMaterialization {
    pub plugin_id: PluginId,
    pub scope: RemotePluginScope,
    pub discoverability: Option<RemotePluginShareDiscoverability>,
    pub authenticated_account_id: Option<String>,
    /// None means verification was incomplete. An empty map means no hooks need trust.
    pub staged_hook_hashes: Option<BTreeMap<String, String>>,
}

/// A local plugin and the runtime categories affected by its bundle or installed-state change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemotePluginChange {
    pub plugin_id: String,
    pub capabilities: RemotePluginCapabilities,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RemoteInstalledPluginBundleSyncOutcome {
    /// Internal provenance for materialization-owned hook trust, not runtime change reporting.
    pub materialized_remote_plugins: Vec<RemotePluginMaterialization>,
    /// Affected plugins with capabilities from either side of the change, including removals.
    /// Installed-state removals do not depend on cache cleanup succeeding.
    pub changed_plugins: Vec<RemotePluginChange>,
    pub failed_remote_plugin_ids: Vec<String>,
    /// Failures that leave an otherwise valid installed plugin unavailable locally.
    pub failed_materialization_remote_plugin_ids: Vec<String>,
}

pub(crate) struct RemoteInstalledPluginBundleSyncResult {
    pub(crate) outcome: RemoteInstalledPluginBundleSyncOutcome,
    pub(crate) installed_plugins: Vec<RemoteInstalledPlugin>,
}

#[derive(Debug, thiserror::Error)]
pub enum RemoteInstalledPluginBundleSyncError {
    #[error("{0}")]
    Catalog(#[from] RemotePluginCatalogError),

    #[error("{0}")]
    Store(#[from] PluginStoreError),

    #[error("timed out waiting for another remote plugin cache mutation; retry")]
    LockTimeout,

    #[error("remote plugin state changed during reconciliation; retry reconciliation")]
    Superseded,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct RemotePluginCacheMutationKey {
    plugin_cache_root: PathBuf,
    marketplace_name: String,
    plugin_name: String,
}

pub struct RemotePluginCacheMutationGuard {
    key: RemotePluginCacheMutationKey,
}

pub(crate) fn remote_installed_plugin_bundle_sync_gate(codex_home: &Path) -> Arc<RemoteCacheGate> {
    let plugin_cache_root = remote_plugin_cache_root(codex_home);
    let gates =
        REMOTE_INSTALLED_PLUGIN_BUNDLE_SYNC_GATES.get_or_init(|| Mutex::new(HashMap::new()));
    let mut gates = match gates.lock() {
        Ok(gates) => gates,
        Err(err) => err.into_inner(),
    };
    if let Some(gate) = gates.get(&plugin_cache_root).and_then(Weak::upgrade) {
        return gate;
    }
    let gate = RemoteCacheGate::new(codex_home.to_owned());
    gates.insert(plugin_cache_root, Arc::downgrade(&gate));
    gate
}

pub async fn sync_remote_installed_plugin_bundles_once(
    codex_home: PathBuf,
    config: &RemotePluginServiceConfig,
    auth: Option<&CodexAuth>,
) -> Result<RemoteInstalledPluginBundleSyncOutcome, RemoteInstalledPluginBundleSyncError> {
    let writer = remote_installed_plugin_bundle_sync_gate(&codex_home)
        .acquire()
        .await?;
    let result = sync_remote_installed_plugin_bundles_once_with_snapshot(
        writer, config, auth, /*hook_config*/ None, /*previous_enabled*/ None,
    )
    .await?;
    Ok(result.outcome)
}

fn staged_hook_hashes(plan: &PreparedReconcile) -> HashMap<PluginId, BTreeMap<String, String>> {
    let mut hashes = HashMap::new();
    for (id, root) in plan.staged_hook_bundles() {
        let Some(loaded) = crate::manifest::load_plugin_manifest_with_format(root.as_path()) else {
            continue;
        };
        let (sources, _) = crate::loader::load_plugin_hooks(
            root,
            id,
            &plan.store().plugin_data_root_for_format(id, loaded.format),
            &loaded.manifest.paths,
            loaded.format,
        );
        let hooks = codex_hooks::list_hooks(codex_hooks::HooksConfig {
            feature_enabled: true,
            plugin_hook_sources: sources,
            ..Default::default()
        });
        hashes.insert(
            id.clone(),
            hooks
                .hooks
                .into_iter()
                .map(|hook| (hook.key, hook.current_hash))
                .collect(),
        );
    }
    hashes
}

pub(crate) async fn sync_remote_installed_plugin_bundles_once_with_snapshot(
    writer: RemoteCacheWriter,
    config: &RemotePluginServiceConfig,
    auth: Option<&CodexAuth>,
    hook_config: Option<&PluginsConfigToml>,
    previous_enabled: Option<&HashMap<PluginId, bool>>,
) -> Result<RemoteInstalledPluginBundleSyncResult, RemoteInstalledPluginBundleSyncError> {
    let auth = ensure_chatgpt_auth(auth)?;
    let codex_home = writer.codex_home().to_owned();
    let authenticated_account_id = auth.get_account_id();
    let hook_config = hook_config.filter(|_| authenticated_account_id.is_some());
    let plan = PreparedReconcile::prepare(writer, config, auth, BundleSelection::All(hook_config))
        .await
        .map_err(|err| match err {
            PrepareError::Catalog(e) => RemoteInstalledPluginBundleSyncError::Catalog(e),
            PrepareError::Store(e) => RemoteInstalledPluginBundleSyncError::Store(e),
        })?;
    let store = plan.store().clone();
    let mut installed_plugins = Vec::new();
    let mut installed_metadata_by_id = HashMap::new();
    for (id, row) in plan.installed_plugins() {
        installed_plugins.push(super::installed_plugin_metadata(id, row));
        installed_metadata_by_id.insert(id.clone(), (row.plugin.scope, row.plugin.discoverability));
    }
    installed_plugins.sort_by(|left, right| {
        left.marketplace_name
            .cmp(&right.marketplace_name)
            .then_with(|| left.id.cmp(&right.id))
    });

    // Report metadata changes even if cache cleanup fails.
    let mut changed_plugins = BTreeMap::new();
    if let Some(enabled) = previous_enabled {
        let removed = enabled
            .keys()
            .filter(|id| !installed_metadata_by_id.contains_key(*id));
        let toggled = plan.installed_plugins().filter_map(|(id, row)| {
            (enabled.get(id).copied().unwrap_or_default() != row.enabled).then_some(id)
        });
        for id in removed.chain(toggled) {
            let key = id.as_key();
            if changed_plugins.contains_key(&key) || store.active_plugin_root(id).is_none() {
                continue;
            }
            let mut capabilities = RemotePluginCapabilities::default();
            capabilities.include_active_bundle(&store, id).await;
            changed_plugins.insert(key, capabilities);
        }
    }
    let mut previous = HashMap::new();
    for id in plan.pending_changes() {
        if !changed_plugins.contains_key(&id.as_key()) {
            let mut capabilities = RemotePluginCapabilities::default();
            capabilities.include_active_bundle(&store, id).await;
            previous.insert(id.clone(), capabilities);
        }
    }
    let (plan, mut staged_hashes) =
        if hook_config.is_some() && plan.staged_hook_bundles().next().is_some() {
            tokio::task::spawn_blocking(move || {
                let hashes = staged_hook_hashes(&plan);
                (plan, hashes)
            })
            .await
            .map_err(|err| {
                PluginStoreError::Invalid(format!("failed to inspect staged hooks: {err}"))
            })?
        } else {
            (plan, HashMap::new())
        };
    let changes = plan
        .commit(move |id| {
            is_remote_plugin_cache_mutation_in_flight(
                &codex_home,
                &id.marketplace_name,
                &id.plugin_name,
            )
        })
        .await?;
    let failed_remote_plugin_ids = changes.failed_remote_plugin_ids();
    if let Some(err) = changes.cleanup_error {
        warn!(error = %err, "failed to remove stale remote plugin cache entries");
    }
    for id in changes.removed {
        changed_plugins
            .entry(id.as_key())
            .or_insert_with(|| previous.remove(&id).unwrap_or_default());
    }

    for id in changes
        .materialized_plugins
        .iter()
        .chain(&changes.materialized_concurrently)
    {
        let capabilities = changed_plugins
            .entry(id.as_key())
            .or_insert_with(|| previous.remove(id).unwrap_or_default());
        capabilities.include_active_bundle(&store, id).await;
    }

    let mut materialized_remote_plugins = Vec::new();
    for id in changes
        .materialized_plugins
        .into_iter()
        .chain(changes.hook_checks)
    {
        let (scope, discoverability) = installed_metadata_by_id[&id];
        materialized_remote_plugins.push(RemotePluginMaterialization {
            staged_hook_hashes: staged_hashes.remove(&id),
            plugin_id: id,
            scope,
            discoverability,
            authenticated_account_id: authenticated_account_id.clone(),
        });
    }
    Ok(RemoteInstalledPluginBundleSyncResult {
        outcome: RemoteInstalledPluginBundleSyncOutcome {
            materialized_remote_plugins,
            changed_plugins: changed_plugins
                .into_iter()
                .map(|(plugin_id, capabilities)| RemotePluginChange {
                    plugin_id,
                    capabilities,
                })
                .collect(),
            failed_materialization_remote_plugin_ids: changes.failed_ids.into_iter().collect(),
            failed_remote_plugin_ids,
        },
        installed_plugins,
    })
}

pub fn mark_remote_plugin_cache_mutation_in_flight(
    codex_home: &Path,
    marketplace_name: &str,
    plugin_name: &str,
) -> RemotePluginCacheMutationGuard {
    let key = RemotePluginCacheMutationKey {
        plugin_cache_root: remote_plugin_cache_root(codex_home),
        marketplace_name: marketplace_name.to_string(),
        plugin_name: plugin_name.to_string(),
    };
    let mutations =
        REMOTE_PLUGIN_CACHE_MUTATIONS_IN_FLIGHT.get_or_init(|| Mutex::new(HashMap::new()));
    let mut mutations = match mutations.lock() {
        Ok(mutations) => mutations,
        Err(err) => err.into_inner(),
    };
    *mutations.entry(key.clone()).or_default() += 1;
    RemotePluginCacheMutationGuard { key }
}

impl Drop for RemotePluginCacheMutationGuard {
    fn drop(&mut self) {
        let Some(mutations) = REMOTE_PLUGIN_CACHE_MUTATIONS_IN_FLIGHT.get() else {
            return;
        };
        let mut mutations = match mutations.lock() {
            Ok(mutations) => mutations,
            Err(err) => err.into_inner(),
        };
        if let Some(count) = mutations.get_mut(&self.key) {
            *count -= 1;
            if *count == 0 {
                mutations.remove(&self.key);
            }
        }
    }
}

fn remote_plugin_cache_root(codex_home: &Path) -> PathBuf {
    codex_home.join(PLUGINS_CACHE_DIR)
}

fn is_remote_plugin_cache_mutation_in_flight(
    codex_home: &Path,
    marketplace_name: &str,
    plugin_name: &str,
) -> bool {
    let Some(mutations) = REMOTE_PLUGIN_CACHE_MUTATIONS_IN_FLIGHT.get() else {
        return false;
    };
    let mutations = match mutations.lock() {
        Ok(mutations) => mutations,
        Err(err) => err.into_inner(),
    };
    mutations.contains_key(&RemotePluginCacheMutationKey {
        plugin_cache_root: remote_plugin_cache_root(codex_home),
        marketplace_name: marketplace_name.to_string(),
        plugin_name: plugin_name.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use crate::remote::REMOTE_CREATED_BY_ME_MARKETPLACE_NAME;
    use crate::remote::REMOTE_GLOBAL_MARKETPLACE_NAME;
    use crate::remote::REMOTE_WORKSPACE_MARKETPLACE_NAME;
    use crate::remote::REMOTE_WORKSPACE_SHARED_WITH_ME_MARKETPLACE_NAME;
    use crate::remote::REMOTE_WORKSPACE_SHARED_WITH_ME_PRIVATE_MARKETPLACE_NAME;
    use crate::remote::REMOTE_WORKSPACE_SHARED_WITH_ME_UNLISTED_MARKETPLACE_NAME;

    use super::*;
    use crate::store::PluginStore;
    use pretty_assertions::assert_eq;
    use serde_json::json;
    use wiremock::Mock;
    use wiremock::MockServer;
    use wiremock::ResponseTemplate;
    use wiremock::matchers::method;
    use wiremock::matchers::path;
    use wiremock::matchers::query_param;
    use wiremock::matchers::query_param_is_missing;

    #[tokio::test]
    async fn sync_backfills_matching_legacy_installs_and_reports_unavailable_bundles() {
        let server = MockServer::start().await;
        let codex_home = tempfile::tempdir().expect("create codex home");
        let cached_manifest = codex_home
            .path()
            .join(PLUGINS_CACHE_DIR)
            .join(REMOTE_GLOBAL_MARKETPLACE_NAME)
            .join("linear")
            .join("1.2.3")
            .join(".codex-plugin")
            .join("plugin.json");
        std::fs::create_dir_all(cached_manifest.parent().expect("manifest parent"))
            .expect("create cached plugin manifest parent");
        std::fs::write(&cached_manifest, r#"{"name":"linear","version":"1.2.3"}"#)
            .expect("write cached plugin manifest");
        let remote_plugin_id = "plugins~Plugin_linear";
        Mock::given(method("GET"))
            .and(path("/backend-api/ps/plugins/installed"))
            .and(query_param_is_missing("scope"))
            .and(query_param("limit", "200"))
            .and(query_param("includeDownloadUrls", "true"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "plugins": [
                    {
                        "id": remote_plugin_id,
                        "name": "linear",
                        "scope": "GLOBAL",
                        "installation_policy": "AVAILABLE",
                        "authentication_policy": "ON_USE",
                        "status": "ENABLED",
                        "release": {
                            "version": "1.2.3",
                            "display_name": "Linear",
                            "description": "Track work",
                            "interface": {},
                        },
                        "enabled": true,
                    },
                    {
                        "id": "plugins~Plugin_missing_version",
                        "name": "missing-version",
                        "scope": "GLOBAL",
                        "installation_policy": "AVAILABLE",
                        "authentication_policy": "ON_USE",
                        "status": "ENABLED",
                        "release": {
                            "display_name": "Missing version",
                            "description": "Needs materialization",
                            "interface": {},
                        },
                        "enabled": true,
                    },
                ],
                "pagination": {"next_page_token": null},
            })))
            .expect(1)
            .mount(&server)
            .await;
        let config = RemotePluginServiceConfig::new(
            format!("{}/backend-api", server.uri()),
            crate::test_support::test_http_client_factory(),
            /*product_sku*/ None,
        );
        let auth = CodexAuth::create_dummy_chatgpt_auth_for_testing();

        let outcome = sync_remote_installed_plugin_bundles_once(
            codex_home.path().to_path_buf(),
            &config,
            Some(&auth),
        )
        .await
        .expect("sync current remote plugin bundle");

        assert_eq!(
            outcome,
            RemoteInstalledPluginBundleSyncOutcome {
                failed_remote_plugin_ids: vec!["plugins~Plugin_missing_version".to_string()],
                failed_materialization_remote_plugin_ids: vec![
                    "plugins~Plugin_missing_version".to_string()
                ],
                ..RemoteInstalledPluginBundleSyncOutcome::default()
            }
        );
        let plugin_id = PluginId::new(
            "linear".to_string(),
            REMOTE_GLOBAL_MARKETPLACE_NAME.to_string(),
        )
        .expect("valid plugin id");
        let store = PluginStore::new(codex_home.path().to_path_buf());
        assert_eq!(
            store.remote_plugin_id(&plugin_id).unwrap().as_deref(),
            Some(remote_plugin_id)
        );
        assert!(cached_manifest.exists());
        assert!(
            !codex_home
                .path()
                .join(PLUGINS_CACHE_DIR)
                .join(REMOTE_GLOBAL_MARKETPLACE_NAME)
                .join("missing-version")
                .exists()
        );
    }

    #[tokio::test]
    async fn sync_same_version_conflicting_identity_preserves_receipt_after_download_failure() {
        let server = MockServer::start().await;
        let codex_home = tempfile::tempdir().expect("create codex home");
        let plugin_id = PluginId::new(
            "linear".to_string(),
            REMOTE_GLOBAL_MARKETPLACE_NAME.to_string(),
        )
        .expect("valid plugin id");
        let store = PluginStore::new(codex_home.path().to_path_buf());
        let manifest = store
            .plugin_root(&plugin_id, "1.2.3")
            .join(".codex-plugin/plugin.json");
        std::fs::create_dir_all(manifest.as_path().parent().expect("manifest parent"))
            .expect("create cached plugin directory");
        std::fs::write(manifest.as_path(), r#"{"name":"linear","version":"1.2.3"}"#)
            .expect("write cached plugin manifest");
        store
            .write_remote_plugin_id(&plugin_id, "plugins~Plugin_original")
            .expect("persist original identity");

        // This HTTP mock cannot complete a TLS handshake, so the valid HTTPS bundle URL fails
        // during download without contacting any external service.
        let bundle_url = format!(
            "{}/bundle.tar.gz",
            server.uri().replacen("http://", "https://", 1)
        );
        Mock::given(method("GET"))
            .and(path("/backend-api/ps/plugins/installed"))
            .and(query_param_is_missing("scope"))
            .and(query_param("limit", "200"))
            .and(query_param("includeDownloadUrls", "true"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "plugins": [{
                    "id": "plugins~Plugin_replacement",
                    "name": "linear",
                    "scope": "GLOBAL",
                    "installation_policy": "AVAILABLE",
                    "authentication_policy": "ON_USE",
                    "status": "ENABLED",
                    "release": {
                        "version": "1.2.3",
                        "display_name": "Linear",
                        "description": "Track work",
                        "interface": {},
                        "bundle_download_url": bundle_url,
                    },
                    "enabled": true,
                }],
                "pagination": {"next_page_token": null},
            })))
            .expect(1)
            .mount(&server)
            .await;
        let config = RemotePluginServiceConfig::new(
            format!("{}/backend-api", server.uri()),
            crate::test_support::test_http_client_factory(),
            /*product_sku*/ None,
        );
        let auth = CodexAuth::create_dummy_chatgpt_auth_for_testing();

        let outcome = sync_remote_installed_plugin_bundles_once(
            codex_home.path().to_path_buf(),
            &config,
            Some(&auth),
        )
        .await
        .expect("sync remote catalog");

        assert_eq!(
            outcome.failed_materialization_remote_plugin_ids,
            vec!["plugins~Plugin_replacement".to_string()]
        );
        assert_eq!(
            store
                .remote_plugin_id(&plugin_id)
                .expect("read original receipt"),
            Some("plugins~Plugin_original".to_string())
        );
        assert!(manifest.as_path().is_file());
    }

    #[tokio::test]
    async fn sync_all_scopes_paginates_and_reconciles_each_marketplace() {
        let server = MockServer::start().await;
        let codex_home = tempfile::tempdir().expect("create codex home");
        let cached_plugins = [
            (
                REMOTE_GLOBAL_MARKETPLACE_NAME,
                "global-plugin",
                "GLOBAL",
                None,
            ),
            (
                REMOTE_CREATED_BY_ME_MARKETPLACE_NAME,
                "user-plugin",
                "USER",
                None,
            ),
            (
                REMOTE_WORKSPACE_MARKETPLACE_NAME,
                "workspace-plugin",
                "WORKSPACE",
                Some("LISTED"),
            ),
            (
                REMOTE_WORKSPACE_SHARED_WITH_ME_MARKETPLACE_NAME,
                "shared-plugin",
                "WORKSPACE",
                Some("PRIVATE"),
            ),
        ];
        for (marketplace_name, plugin_name, _, _) in cached_plugins {
            for cached_plugin_name in [plugin_name, "stale"] {
                let manifest = codex_home
                    .path()
                    .join(PLUGINS_CACHE_DIR)
                    .join(marketplace_name)
                    .join(cached_plugin_name)
                    .join("1.2.3")
                    .join(".codex-plugin")
                    .join("plugin.json");
                std::fs::create_dir_all(manifest.parent().expect("manifest parent"))
                    .expect("create cached plugin manifest parent");
                std::fs::write(
                    &manifest,
                    format!(r#"{{"name":"{cached_plugin_name}","version":"1.2.3"}}"#),
                )
                .expect("write cached plugin manifest");
            }
        }
        let installed_plugins = cached_plugins
            .iter()
            .map(|(_, plugin_name, scope, discoverability)| {
                let mut plugin = json!({
                    "id": format!("plugins~Plugin_{plugin_name}"),
                    "name": plugin_name,
                    "scope": scope,
                    "installation_policy": "AVAILABLE",
                    "authentication_policy": "ON_USE",
                    "status": "ENABLED",
                    "release": {
                        "version": "1.2.3",
                        "display_name": plugin_name,
                        "description": "Installed plugin",
                        "interface": {},
                    },
                    "enabled": true,
                });
                if let Some(discoverability) = discoverability {
                    plugin["discoverability"] = json!(discoverability);
                }
                plugin
            })
            .collect::<Vec<_>>();
        Mock::given(method("GET"))
            .and(path("/backend-api/ps/plugins/installed"))
            .and(query_param_is_missing("scope"))
            .and(query_param("limit", "200"))
            .and(query_param("includeDownloadUrls", "true"))
            .and(query_param_is_missing("pageToken"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "plugins": &installed_plugins[..2],
                "pagination": {"next_page_token": "page-2"},
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/backend-api/ps/plugins/installed"))
            .and(query_param_is_missing("scope"))
            .and(query_param("limit", "200"))
            .and(query_param("includeDownloadUrls", "true"))
            .and(query_param("pageToken", "page-2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "plugins": &installed_plugins[2..],
                "pagination": {"next_page_token": null},
            })))
            .expect(1)
            .mount(&server)
            .await;
        let (config, selected_urls) = crate::test_support::recording_remote_plugin_service_config(
            format!("{}/backend-api", server.uri()),
        );
        let auth = CodexAuth::create_dummy_chatgpt_auth_for_testing();

        let outcome = sync_remote_installed_plugin_bundles_once(
            codex_home.path().to_path_buf(),
            &config,
            Some(&auth),
        )
        .await
        .expect("sync installed plugins across every marketplace");
        let store = PluginStore::new(codex_home.path().to_owned());
        let mut removed_cache_plugin_ids = cached_plugins
            .iter()
            .map(|(marketplace_name, _, _, _)| format!("stale@{marketplace_name}"))
            .collect::<Vec<_>>();
        removed_cache_plugin_ids.sort();

        assert_eq!(
            outcome,
            RemoteInstalledPluginBundleSyncOutcome {
                materialized_remote_plugins: Vec::new(),
                changed_plugins: removed_cache_plugin_ids
                    .into_iter()
                    .map(|plugin_id| RemotePluginChange {
                        plugin_id,
                        capabilities: RemotePluginCapabilities::default(),
                    })
                    .collect(),
                failed_remote_plugin_ids: Vec::new(),
                failed_materialization_remote_plugin_ids: Vec::new(),
            }
        );
        assert_eq!(
            crate::test_support::recorded_http_client_urls(&selected_urls),
            vec![
                format!(
                    "{}/backend-api/ps/plugins/installed?limit=200&includeDownloadUrls=true",
                    server.uri()
                ),
                format!(
                    "{}/backend-api/ps/plugins/installed?limit=200&includeDownloadUrls=true&pageToken=page-2",
                    server.uri()
                ),
            ]
        );
        for (marketplace_name, plugin_name, _, _) in cached_plugins {
            let plugin_root = codex_home
                .path()
                .join(PLUGINS_CACHE_DIR)
                .join(marketplace_name)
                .join(plugin_name);
            assert!(
                plugin_root
                    .join("1.2.3/.codex-plugin/plugin.json")
                    .is_file()
            );
            let id = PluginId::new(plugin_name.to_owned(), marketplace_name.to_owned()).unwrap();
            assert_eq!(
                store.remote_plugin_id(&id).unwrap(),
                Some(format!("plugins~Plugin_{plugin_name}"))
            );
            assert!(
                !codex_home
                    .path()
                    .join(PLUGINS_CACHE_DIR)
                    .join(marketplace_name)
                    .join("stale")
                    .exists()
            );
        }
    }

    #[tokio::test]
    async fn stale_remote_cleanup_respects_overlapping_mutations_and_legacy_marketplaces() {
        let home = tempfile::tempdir().unwrap();
        let store = PluginStore::new(home.path().to_owned());
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/backend-api/ps/plugins/installed"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "plugins":[], "pagination":{"next_page_token":null}
            })))
            .mount(&server)
            .await;
        let config = RemotePluginServiceConfig::new(
            format!("{}/backend-api", server.uri()),
            crate::test_support::test_http_client_factory(),
            /*product_sku*/ None,
        );
        let auth = CodexAuth::create_dummy_chatgpt_auth_for_testing();
        let mut guards = Vec::new();
        for market in [
            REMOTE_WORKSPACE_SHARED_WITH_ME_PRIVATE_MARKETPLACE_NAME,
            REMOTE_WORKSPACE_SHARED_WITH_ME_UNLISTED_MARKETPLACE_NAME,
        ] {
            let id = PluginId::new("linear".into(), market.into()).unwrap();
            std::fs::create_dir_all(store.plugin_root(&id, "1.0.0").as_path()).unwrap();
            store.write_remote_plugin_id(&id, "plugins~linear").unwrap();
            guards.push(mark_remote_plugin_cache_mutation_in_flight(
                home.path(),
                market,
                "linear",
            ));
            let guard = mark_remote_plugin_cache_mutation_in_flight(home.path(), market, "linear");
            drop(guard);
        }
        let guarded =
            sync_remote_installed_plugin_bundles_once(home.path().to_owned(), &config, Some(&auth))
                .await
                .unwrap();
        assert_eq!(guarded, RemoteInstalledPluginBundleSyncOutcome::default());
        drop(guards);
        let removed =
            sync_remote_installed_plugin_bundles_once(home.path().to_owned(), &config, Some(&auth))
                .await
                .unwrap();
        assert_eq!(
            removed.changed_plugins,
            [
                "linear@workspace-shared-with-me-private",
                "linear@workspace-shared-with-me-unlisted"
            ]
            .map(|key| RemotePluginChange {
                plugin_id: key.to_string(),
                capabilities: RemotePluginCapabilities::default()
            })
        );
    }
}
