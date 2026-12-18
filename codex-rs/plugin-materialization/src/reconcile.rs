//! Validate the full inventory and stage complete entries before pausing discovery.
//! Hold the in-process writer permit through publication and inspection.

use crate::remote::InstalledPluginDisplayAssets;
use crate::remote::REMOTE_INSTALLED_MARKETPLACE_DISPLAY_ORDER;
use crate::remote::RemoteInstalledPluginScope;
use crate::remote::RemotePluginCatalogError;
use crate::remote::RemotePluginInstalledItem;
use crate::remote::RemotePluginServiceConfig;
use crate::remote::fetch_installed_plugins;
use crate::remote::is_valid_remote_plugin_id;
use crate::remote_bundle::RemotePluginBundleInstallError;
use crate::remote_bundle::download_remote_plugin_bundle;
use crate::remote_bundle::validate_remote_plugin_bundle;
use crate::store::InstallManifest;
use crate::store::PluginStore;
use crate::store::PluginStoreEntryState;
use crate::store::PluginStoreError;
use crate::store::RemoteCacheWriter;
use crate::store::RemoteReplacement;
use crate::store::StagedBundle;
use crate::store::cleanup_backup;
use crate::store::replace_remote_plugin_root;
use crate::store::validate_install_name;
use codex_core_plugin_common::installed::MAX_REMOTE_PLUGIN_ID_BYTES;
use codex_core_plugin_common::plugin_id::PluginId;
use codex_login::CodexAuth;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::io;

#[derive(Clone, Copy, PartialEq)]
pub enum BundleSelection {
    All,
    /// Include unknown requirements because release metadata can omit an implicit `.mcp.json`.
    RequiresExecutor,
}

#[derive(Debug, thiserror::Error)]
pub enum PrepareError {
    #[error(transparent)]
    Catalog(#[from] RemotePluginCatalogError),
    #[error(transparent)]
    Store(#[from] PluginStoreError),
}

enum PendingUpdate {
    Install {
        bundle: StagedBundle,
        before: PluginStoreEntryState,
    },
    BackfillReceipt {
        remote_id: String,
        version: String,
    },
}

pub struct PreparedReconcile {
    store: PluginStore,
    rows: Vec<(PluginId, RemotePluginInstalledItem)>,
    pending_updates: HashMap<PluginId, PendingUpdate>,
    pending_removals: Vec<(PluginId, PluginStoreEntryState)>,
    changes: BundleChanges,
}

pub struct BundleChanges {
    _writer: RemoteCacheWriter,
    pub materialized_plugins: Vec<PluginId>,
    /// Another writer published these releases. Refresh runtimes without granting hook trust.
    pub materialized_concurrently: Vec<PluginId>,
    pub removed: Vec<PluginId>,
    pub receipts_changed: bool,
    pub failed_ids: BTreeSet<String>,
    failed_backfill_ids: BTreeSet<String>,
    pub cache_write_failed: bool,
    pub cleanup_error: Option<PluginStoreError>,
}

impl BundleChanges {
    pub fn failed_remote_plugin_ids(&self) -> Vec<String> {
        self.failed_ids
            .union(&self.failed_backfill_ids)
            .cloned()
            .collect()
    }
}

impl PreparedReconcile {
    pub async fn prepare(
        writer: RemoteCacheWriter,
        config: &RemotePluginServiceConfig,
        auth: &CodexAuth,
        selection: BundleSelection,
    ) -> Result<Self, PrepareError> {
        let store = PluginStore::try_new(writer.codex_home().to_owned())?;
        let config = &config.for_current_account();
        let assets = match selection {
            BundleSelection::All => InstalledPluginDisplayAssets::Include,
            BundleSelection::RequiresExecutor => InstalledPluginDisplayAssets::Skip,
        };
        let raw = fetch_installed_plugins(
            config,
            auth,
            RemoteInstalledPluginScope::All,
            /*include_download_urls*/ true,
            assets,
        )
        .await?;
        let mut rows = Vec::with_capacity(raw.len());
        for row in raw {
            rows.push((row.plugin.local_plugin_id()?, row));
        }
        let mut plan = Self {
            store,
            rows,
            pending_updates: HashMap::new(),
            pending_removals: Vec::new(),
            changes: BundleChanges {
                _writer: writer,
                materialized_plugins: Vec::new(),
                materialized_concurrently: Vec::new(),
                removed: Vec::new(),
                receipts_changed: false,
                failed_ids: BTreeSet::new(),
                failed_backfill_ids: BTreeSet::new(),
                cache_write_failed: false,
                cleanup_error: None,
            },
        };
        let selected = plan.rows.iter().filter(|(_, row)| {
            selection == BundleSelection::All || row.plugin.release.requires_executor != Some(false)
        });
        let mut failed_releases = Vec::new();
        for (id, row) in selected {
            let plugin = &row.plugin;
            if plugin.id.len() > MAX_REMOTE_PLUGIN_ID_BYTES
                || !is_valid_remote_plugin_id(&plugin.id)
            {
                plan.changes.failed_ids.insert(plugin.id.clone());
                continue;
            }
            if plan.is_staged(id, row) {
                continue;
            }
            match plan.stage(config, auth, id, row).await {
                Ok(Some(staged)) => {
                    plan.pending_updates.insert(id.clone(), staged);
                }
                Ok(None) => {
                    plan.pending_updates.remove(id);
                }
                Err(err) => {
                    let category = match &err {
                        RemotePluginBundleInstallError::MissingBundleDownloadUrl { .. } => {
                            Some("missing_download_url".to_owned())
                        }
                        _ => err.sub_error_type(),
                    };
                    tracing::warn!(
                        plugin_id = %id.as_key(),
                        category,
                        download_failure = err.download_failure_reason(),
                        "failed to stage remote plugin"
                    );
                    failed_releases.push((id, row));
                }
            }
        }
        // A later page can retry the same release. Commit reports any publication failure.
        for (id, row) in failed_releases {
            if !plan.is_staged(id, row) {
                plan.changes.failed_ids.insert(row.plugin.id.clone());
            }
        }
        if let Err(e) = plan.find_removals().await {
            plan.changes.cleanup_error = Some(PluginStoreError::io(
                "failed to scan remote plugin cache",
                e,
            ));
        }
        Ok(plan)
    }

    fn is_staged(&self, id: &PluginId, row: &RemotePluginInstalledItem) -> bool {
        self.pending_updates.get(id).is_some_and(|update| {
            let (remote_id, version) = match update {
                PendingUpdate::Install { bundle, .. } => (&bundle.remote_id, &bundle.version),
                PendingUpdate::BackfillReceipt { remote_id, version } => (remote_id, version),
            };
            *remote_id == row.plugin.id
                && row.plugin.release.version.as_deref().map(str::trim) == Some(version.as_str())
        })
    }

    async fn stage(
        &self,
        config: &RemotePluginServiceConfig,
        auth: &CodexAuth,
        id: &PluginId,
        row: &RemotePluginInstalledItem,
    ) -> Result<Option<PendingUpdate>, RemotePluginBundleInstallError> {
        let plugin = &row.plugin;
        let version = plugin.release.version.as_deref().map(str::trim);
        let root = self.store.plugin_base_root(id);
        let before = PluginStoreEntryState::read(root.as_path())?;
        // Inspect the linked installation for cache hits, but replace only the link on upgrade.
        let linked = if matches!(before, PluginStoreEntryState::Symlink { .. })
            && let Ok(target) = root.as_path().canonicalize()
        {
            Some(PluginStoreEntryState::read(&target)?)
        } else {
            None
        };
        match linked.as_ref().unwrap_or(&before) {
            PluginStoreEntryState::Remote {
                id,
                version: Some(local),
            } if *id == plugin.id && Some(local.as_str()) == version => {
                return Ok(None);
            }
            // Local plugins must not share a marketplace and name with a remote plugin.
            PluginStoreEntryState::MissingReceipt { version: local }
                if Some(local.as_str()) == version
                    && validate_install_name(
                        root.join(local).as_path(),
                        InstallManifest::OnDisk,
                        id,
                    )
                    .is_ok() =>
            {
                return Ok(Some(PendingUpdate::BackfillReceipt {
                    remote_id: plugin.id.clone(),
                    version: local.clone(),
                }));
            }
            PluginStoreEntryState::Remote { .. }
            | PluginStoreEntryState::Symlink { .. }
            | PluginStoreEntryState::MissingReceipt { .. }
            | PluginStoreEntryState::Replaceable { .. }
            | PluginStoreEntryState::Absent => {}
        }
        let bundle = validate_remote_plugin_bundle(
            &plugin.id,
            &id.marketplace_name,
            plugin.scope,
            &plugin.name,
            version,
            &plugin.release.archive_download,
            plugin.release.app_manifest.clone(),
        )?;
        let download = download_remote_plugin_bundle(config, Some(auth), bundle).await?;
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || download.stage(&store))
            .await
            .map_err(|_| PluginStoreError::Invalid("plugin staging task failed".into()))?
            .map(|bundle| Some(PendingUpdate::Install { bundle, before }))
    }

    async fn find_removals(&mut self) -> io::Result<()> {
        let listed = self.rows.iter().map(|(id, _)| id).collect::<HashSet<_>>();
        for (marketplace, _) in REMOTE_INSTALLED_MARKETPLACE_DISPLAY_ORDER {
            let root = self.store.root().join(marketplace);
            if root.as_path().is_symlink() && !root.as_path().is_dir() {
                continue;
            }
            let mut entries = match tokio::fs::read_dir(root.as_path()).await {
                Ok(entries) => entries,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            while let Some(entry) = entries.next_entry().await? {
                let Ok(name) = entry.file_name().into_string() else {
                    continue;
                };
                let Ok(id) = PluginId::new(name, marketplace.to_owned()) else {
                    continue;
                };
                if listed.contains(&id) {
                    continue;
                }
                if let Ok(before) =
                    PluginStoreEntryState::read(self.store.plugin_base_root(&id).as_path())
                    && before != PluginStoreEntryState::Absent
                {
                    self.pending_removals.push((id, before));
                }
            }
        }
        Ok(())
    }

    pub fn store(&self) -> &PluginStore {
        &self.store
    }

    pub fn installed_plugins(
        &self,
    ) -> impl Iterator<Item = (&PluginId, &RemotePluginInstalledItem)> {
        self.rows.iter().map(|(id, row)| (id, row))
    }

    pub fn changes_if_no_writes(&self) -> Option<&BundleChanges> {
        (self.pending_updates.is_empty() && self.pending_removals.is_empty())
            .then_some(&self.changes)
    }

    pub fn pending_changes(&self) -> impl Iterator<Item = &PluginId> {
        self.pending_updates
            .iter()
            .filter_map(|(id, update)| match update {
                PendingUpdate::Install { .. } => Some(id),
                PendingUpdate::BackfillReceipt { .. } => None,
            })
            .chain(self.pending_removals.iter().map(|(id, _)| id))
    }

    /// Commit without network I/O. Recheck ownership in case a non-participating
    /// writer created or replaced an installation while its download was staged.
    pub async fn commit(
        self,
        skip_removal: impl Fn(&PluginId) -> bool + Send + 'static,
    ) -> Result<BundleChanges, PluginStoreError> {
        tokio::task::spawn_blocking(move || {
            let mut changes = self.changes;
            let mut backups = Vec::new();
            for (id, update) in self.pending_updates {
                let (update, before) = match update {
                    PendingUpdate::Install { bundle, before } => (bundle, before),
                    PendingUpdate::BackfillReceipt { remote_id, version } => {
                        if let Err(err) = self.store.backfill_remote_plugin_id(&id, &version, &remote_id) {
                            tracing::warn!(category = ?err.sub_error_type(), "failed to backfill remote plugin receipt");
                            changes.cache_write_failed = true;
                            if self.store.active_plugin_version(&id).as_deref() == Some(version.as_str()) {
                                changes.failed_backfill_ids.insert(remote_id);
                            } else {
                                changes.failed_ids.insert(remote_id);
                            }
                        } else {
                            changes.receipts_changed = true;
                        }
                        continue;
                    }
                };
                let live = self.store.plugin_base_root(&update.id);
                match replace_remote_plugin_root(live.as_path(), Some(&update), &before) {
                    Ok(RemoteReplacement::Applied(backup)) => {
                        backups.extend(backup);
                        changes.materialized_plugins.push(update.id);
                    }
                    Ok(RemoteReplacement::SameReleaseInstalled) => {
                        changes.materialized_concurrently.push(update.id);
                        changes.cache_write_failed = true;
                    }
                    Err(err) => {
                        tracing::warn!(category = ?err.sub_error_type(), "failed to activate remote plugin");
                        changes.cache_write_failed = true;
                        changes.failed_ids.insert(update.remote_id);
                    }
                }
            }
            for (id, before) in self.pending_removals {
                let root = self.store.plugin_base_root(&id);
                if skip_removal(&id) || !PluginStoreEntryState::read(root.as_path()).is_ok_and(|entry| entry == before) {
                    continue;
                }
                match replace_remote_plugin_root(root.as_path(), /*staged*/ None, &before) {
                    Ok(RemoteReplacement::Applied(backup)) => {
                        backups.extend(backup);
                        changes.removed.push(id);
                    }
                    Ok(RemoteReplacement::SameReleaseInstalled) => unreachable!("removal has no staged release"),
                    Err(err) => {
                        changes.cache_write_failed = true;
                        changes.cleanup_error = Some(err);
                        break;
                    }
                }
            }
            // Discovery can resume while we delete the detached entries.
            if !backups.is_empty() {
                tokio::task::spawn_blocking(move || {
                    for backup in backups {
                        cleanup_backup(backup);
                    }
                });
            }
            changes
        })
        .await
        .map_err(|_| PluginStoreError::Invalid("plugin commit task failed".into()))
    }
}

#[cfg(test)]
#[path = "reconcile_tests.rs"]
mod tests;
