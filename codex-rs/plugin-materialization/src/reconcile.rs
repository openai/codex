//! Validate the full inventory and stage complete entries before pausing discovery.
//! Hold the in-process writer permit through publication and inspection.

use crate::remote::InstalledPluginDisplayAssets;
use crate::remote::REMOTE_INSTALLED_MARKETPLACE_DISPLAY_ORDER;
use crate::remote::REMOTE_WORKSPACE_MARKETPLACE_NAME;
use crate::remote::RemoteInstalledPluginScope;
use crate::remote::RemotePluginCatalogError;
use crate::remote::RemotePluginInstalledItem;
use crate::remote::RemotePluginServiceConfig;
use crate::remote::fetch_installed_plugins;
use crate::remote::is_valid_remote_plugin_id;
use crate::remote_bundle::RemotePluginBundleInstallError;
use crate::remote_bundle::UnverifiedBundle;
use crate::remote_bundle::ValidatedRemotePluginBundle;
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
use crate::store::validated_install_manifest;
use codex_config::types::PluginsConfigToml;
use codex_core_plugin_common::installed::MAX_REMOTE_PLUGIN_ID_BYTES;
use codex_core_plugin_common::plugin_id::PluginId;
use codex_login::CodexAuth;
use codex_utils_absolute_path::AbsolutePathBuf;
use futures::future::join_all;
use sha2::Digest;
use sha2::Sha256;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::io;
use std::path::Path;

const MAX_PARALLEL_DOWNLOADS: usize = 8;
const MAX_BATCH_BYTES: u64 = 16 * 1024 * 1024;

fn download_limit() -> usize {
    std::env::var("CODEX_MAX_PARALLEL_PLUGIN_DOWNLOADS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(1)
        .clamp(1, MAX_PARALLEL_DOWNLOADS)
}

#[derive(Clone, Copy)]
pub enum BundleSelection<'a> {
    /// App-server supplies plugin settings when it can claim executor-installed hooks.
    All(Option<&'a PluginsConfigToml>),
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
    VerifyHooks(StagedBundle),
    BackfillReceipt {
        remote_id: String,
        version: String,
    },
}

enum HookTrustPlan {
    Skip,
    InstallAndVerify,
    VerifyOnly,
}

struct StagingContext {
    before: PluginStoreEntryState,
    hook_trust: HookTrustPlan,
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
    pub hook_checks: Vec<PluginId>,
    pub materialized_plugins: Vec<PluginId>,
    /// Another writer published these releases. Refresh runtimes even if no hooks need verification.
    pub materialized_concurrently: Vec<PluginId>,
    pub removed: Vec<PluginId>,
    pub receipts_changed: bool,
    pub failed_ids: BTreeSet<String>,
    failed_backfill_ids: BTreeSet<String>,
    pub cache_write_failed: bool,
    pub cleanup_error: Option<PluginStoreError>,
}

// A claim must not change the receipt or consume a concurrent upgrade's marker.
fn pending_hook_trust_file(remote_id: &str, version: &str) -> String {
    let release = Sha256::digest(format!("{remote_id}\0{version}"));
    format!(".codex-pending-hook-trust-{release:x}")
}

pub fn pending_hook_trust_root(store: &PluginStore, plugin: &PluginId) -> Option<AbsolutePathBuf> {
    if plugin.marketplace_name != REMOTE_WORKSPACE_MARKETPLACE_NAME {
        return None;
    }
    let root = store.plugin_base_root(plugin);
    let (entry, linked) = read_entry_and_link_target(root.as_path()).ok()?;
    let PluginStoreEntryState::Remote {
        id,
        version: Some(version),
    } = linked.unwrap_or(entry)
    else {
        return None;
    };
    root.join(pending_hook_trust_file(&id, &version))
        .as_path()
        .is_file()
        .then(|| root.join(version))
}

impl BundleChanges {
    fn claim_pending_hook_trust(&mut self, store: &PluginStore, bundle: &StagedBundle) {
        let root = store.plugin_base_root(&bundle.id);
        let marker = root.join(pending_hook_trust_file(&bundle.remote_id, &bundle.version));
        match std::fs::remove_file(marker.as_path()) {
            Ok(()) => self.hook_checks.push(bundle.id.clone()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => {
                tracing::warn!(kind = ?err.kind(), "failed to claim pending hook trust");
            }
        }
    }

    pub fn failed_remote_plugin_ids(&self) -> Vec<String> {
        self.failed_ids
            .union(&self.failed_backfill_ids)
            .cloned()
            .collect()
    }
}

// Inspect linked installations for cache hits, but replace only the link on upgrade.
fn read_entry_and_link_target(
    root: &Path,
) -> Result<(PluginStoreEntryState, Option<PluginStoreEntryState>), PluginStoreError> {
    let entry = PluginStoreEntryState::read(root)?;
    let linked = if matches!(entry, PluginStoreEntryState::Symlink { .. })
        && let Ok(target) = root.canonicalize()
    {
        Some(PluginStoreEntryState::read(&target)?)
    } else {
        None
    };
    Ok((entry, linked))
}

fn has_matching_workspace_release(
    store: &PluginStore,
    id: &PluginId,
    remote_id: &str,
    version: Option<&str>,
) -> bool {
    if id.marketplace_name != REMOTE_WORKSPACE_MARKETPLACE_NAME {
        return false;
    }
    let Some(version) = version else {
        return false;
    };
    let root = store.plugin_base_root(id);
    let Ok((entry, linked)) = read_entry_and_link_target(root.as_path()) else {
        return false;
    };
    linked
        .unwrap_or(entry)
        .matches_remote_release(root.as_path(), id, remote_id, version)
        .unwrap_or(false)
}

fn log_staging_error(id: &PluginId, err: &RemotePluginBundleInstallError) {
    let category = match err {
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
}

impl PreparedReconcile {
    pub async fn prepare(
        writer: RemoteCacheWriter,
        config: &RemotePluginServiceConfig,
        auth: &CodexAuth,
        selection: BundleSelection<'_>,
    ) -> Result<Self, PrepareError> {
        let store = PluginStore::try_new(writer.codex_home().to_owned())?;
        let config = &config.for_current_account();
        let assets = match selection {
            BundleSelection::All(_) => InstalledPluginDisplayAssets::Include,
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
                hook_checks: Vec::new(),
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
        let mut limit = download_limit();
        let mut selected = plan
            .rows
            .iter()
            .filter(|(_, row)| {
                matches!(selection, BundleSelection::All(_))
                    || row.plugin.release.requires_executor != Some(false)
            })
            .map(|(id, row)| (id, row))
            .collect::<VecDeque<_>>();
        let mut retries = VecDeque::new();
        let mut failed_releases = Vec::new();
        while !retries.is_empty() || !selected.is_empty() {
            let mut batch = Vec::new();
            if let Some(retry) = retries.pop_front() {
                batch.push(retry);
            }
            let mut remaining = MAX_BATCH_BYTES;
            while batch.len() < limit
                && let Some(&(id, row)) = selected.front()
            {
                let size = row.plugin.release.archive_download.bundle_size_bytes;
                if !batch.is_empty()
                    && (size.is_none_or(|bytes| bytes > remaining)
                        || batch.iter().any(|(pending, _, _, _)| *pending == id))
                {
                    break;
                }
                selected.pop_front();
                if row.plugin.id.len() > MAX_REMOTE_PLUGIN_ID_BYTES
                    || !is_valid_remote_plugin_id(&row.plugin.id)
                {
                    plan.changes.failed_ids.insert(row.plugin.id.clone());
                    continue;
                }
                if plan.is_staged(id, row) {
                    continue;
                }
                match Self::plan(&plan.store, &mut plan.pending_updates, id, row, selection) {
                    Ok(Some((bundle, context))) => {
                        batch.push((id, row, bundle, context));
                        remaining = remaining.saturating_sub(size.unwrap_or(MAX_BATCH_BYTES));
                    }
                    Ok(None) => {}
                    Err(err) => {
                        log_staging_error(id, &err);
                        failed_releases.push((id, row));
                    }
                }
            }
            let parallel = batch.len() > 1;
            let mut downloads = Vec::with_capacity(batch.len());
            for (id, row, bundle, context) in batch {
                let size = row
                    .plugin
                    .release
                    .archive_download
                    .bundle_size_bytes
                    .filter(|_| parallel);
                downloads
                    .push(async move { (id, row, context, bundle.download(config, size).await) });
            }
            for (id, row, context, result) in join_all(downloads).await {
                let result = match result.map_err(|failure| *failure) {
                    Err((bundle, RemotePluginBundleInstallError::DownloadTooLarge { .. }))
                        if parallel =>
                    {
                        limit = 1;
                        retries.push_back((id, row, bundle, context));
                        continue;
                    }
                    other => other.map_err(|(_, err)| err),
                };
                match Self::stage(&plan.store, config, auth, result, context, selection).await {
                    Ok(update) => {
                        plan.pending_updates.insert(id.clone(), update);
                    }
                    Err(err) => {
                        log_staging_error(id, &err);
                        failed_releases.push((id, row));
                    }
                }
            }
        }
        // A later page can retry the same release. Commit reports any publication failure.
        for (id, row) in failed_releases {
            if !plan.is_staged(id, row)
                && !has_matching_workspace_release(
                    &plan.store,
                    id,
                    &row.plugin.id,
                    row.plugin.release.version.as_deref().map(str::trim),
                )
            {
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
                PendingUpdate::Install { bundle, .. } | PendingUpdate::VerifyHooks(bundle) => {
                    (&bundle.remote_id, &bundle.version)
                }
                PendingUpdate::BackfillReceipt { remote_id, version } => (remote_id, version),
            };
            *remote_id == row.plugin.id
                && row.plugin.release.version.as_deref().map(str::trim) == Some(version.as_str())
        })
    }

    fn plan(
        store: &PluginStore,
        pending_updates: &mut HashMap<PluginId, PendingUpdate>,
        id: &PluginId,
        row: &RemotePluginInstalledItem,
        selection: BundleSelection<'_>,
    ) -> Result<Option<(ValidatedRemotePluginBundle, StagingContext)>, RemotePluginBundleInstallError>
    {
        let plugin = &row.plugin;
        let version = plugin.release.version.as_deref().map(str::trim);
        let check_hooks = matches!(selection, BundleSelection::All(Some(plugins))
            if id.marketplace_name == REMOTE_WORKSPACE_MARKETPLACE_NAME
                && row.enabled
                && plugins.allows_plugin(&id.as_key()));
        let root = store.plugin_base_root(id);
        let (before, linked) = read_entry_and_link_target(root.as_path())?;
        let hook_trust = match linked.as_ref().unwrap_or(&before) {
            PluginStoreEntryState::Remote {
                id: remote_id,
                version: Some(local),
            } if *remote_id == plugin.id && Some(local.as_str()) == version => {
                if !check_hooks {
                    pending_updates.remove(id);
                    return Ok(None);
                }
                let marker = root.join(pending_hook_trust_file(remote_id, local));
                if !marker.as_path().is_file() {
                    pending_updates.remove(id);
                    return Ok(None);
                }
                HookTrustPlan::VerifyOnly
            }
            // Local plugins must not share a marketplace and name with a remote plugin.
            PluginStoreEntryState::MissingReceipt { version: local }
                if Some(local.as_str()) == version
                    && validated_install_manifest(
                        root.join(local).as_path(),
                        InstallManifest::OnDisk,
                        id,
                    )
                    .is_ok() =>
            {
                pending_updates.insert(
                    id.clone(),
                    PendingUpdate::BackfillReceipt {
                        remote_id: plugin.id.clone(),
                        version: local.clone(),
                    },
                );
                return Ok(None);
            }
            PluginStoreEntryState::Remote { .. }
            | PluginStoreEntryState::Symlink { .. }
            | PluginStoreEntryState::MissingReceipt { .. }
            | PluginStoreEntryState::Replaceable { .. }
            | PluginStoreEntryState::Absent => {
                if check_hooks {
                    HookTrustPlan::InstallAndVerify
                } else {
                    HookTrustPlan::Skip
                }
            }
        };
        let bundle = validate_remote_plugin_bundle(
            &plugin.id,
            &id.marketplace_name,
            plugin.scope,
            &plugin.name,
            version,
            &plugin.release.archive_download,
            plugin.release.app_manifest.clone(),
        )?;
        Ok(Some((bundle, StagingContext { before, hook_trust })))
    }

    async fn stage(
        store: &PluginStore,
        config: &RemotePluginServiceConfig,
        auth: &CodexAuth,
        result: Result<UnverifiedBundle, RemotePluginBundleInstallError>,
        context: StagingContext,
        selection: BundleSelection<'_>,
    ) -> Result<PendingUpdate, RemotePluginBundleInstallError> {
        let download = result?.verify(config, Some(auth)).await?;
        let StagingContext { before, hook_trust } = context;
        let store = store.clone();
        let executor = matches!(selection, BundleSelection::RequiresExecutor);
        let mut bundle = tokio::task::spawn_blocking(move || {
            let bundle = download.stage(&store)?;
            if executor && bundle.hook_root.is_some() {
                let marker = pending_hook_trust_file(&bundle.remote_id, &bundle.version);
                std::fs::File::create_new(bundle.directory.path().join("entry").join(marker))
                    .map_err(|err| {
                        PluginStoreError::io("failed to stage pending hook trust", err)
                    })?;
            }
            Ok::<_, RemotePluginBundleInstallError>(bundle)
        })
        .await
        .map_err(|_| PluginStoreError::Invalid("plugin staging task failed".into()))??;
        Ok(match hook_trust {
            HookTrustPlan::Skip => {
                bundle.hook_root = None;
                PendingUpdate::Install { bundle, before }
            }
            HookTrustPlan::InstallAndVerify => PendingUpdate::Install { bundle, before },
            HookTrustPlan::VerifyOnly => PendingUpdate::VerifyHooks(bundle),
        })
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

    /// Inspect the freshly downloaded hook sources before publishing the bundles.
    pub fn staged_hook_bundles(&self) -> impl Iterator<Item = (&PluginId, &AbsolutePathBuf)> {
        self.pending_updates.iter().filter_map(|(id, update)| {
            let bundle = match update {
                PendingUpdate::Install { bundle, .. } | PendingUpdate::VerifyHooks(bundle) => {
                    bundle
                }
                PendingUpdate::BackfillReceipt { .. } => return None,
            };
            Some((id, bundle.hook_root.as_ref()?))
        })
    }

    pub fn pending_changes(&self) -> impl Iterator<Item = &PluginId> {
        self.pending_updates
            .iter()
            .filter_map(|(id, update)| match update {
                PendingUpdate::Install { .. } => Some(id),
                PendingUpdate::BackfillReceipt { .. } | PendingUpdate::VerifyHooks(_) => None,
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
                    PendingUpdate::VerifyHooks(bundle) => {
                        if has_matching_workspace_release(
                            &self.store,
                            &id,
                            &bundle.remote_id,
                            Some(&bundle.version),
                        ) {
                            changes.claim_pending_hook_trust(&self.store, &bundle);
                        }
                        continue;
                    }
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
                        if update.hook_root.is_some() {
                            changes.claim_pending_hook_trust(&self.store, &update);
                        }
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
