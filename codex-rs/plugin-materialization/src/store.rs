mod writer;
pub use writer::RemoteCacheGate;
pub use writer::RemoteCacheWriter;

use crate::command_migration::migrate_plugin_commands;
use crate::manifest::ManifestCache;
use crate::manifest::PluginManifest;
use crate::manifest::PluginManifestFormat;
use crate::manifest::load_plugin_manifest;
use crate::manifest::parse_plugin_manifest;
use codex_core_plugin_common::plugin_id::PluginId;
use codex_core_plugin_common::plugin_id::validate_plugin_segment;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_plugins::AgentPluginSchemaStatus;
use codex_utils_plugins::agent_plugin_schema_status;
use codex_utils_plugins::find_plugin_manifest_path;
use serde::Deserialize;
use serde_json::Value as JsonValue;
use sha2::Digest;
use sha2::Sha256;
use std::cmp::Ordering;
use std::fs;
use std::io;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

pub use codex_core_plugin_common::installed::DEFAULT_PLUGIN_VERSION;
pub use codex_core_plugin_common::installed::PLUGINS_CACHE_DIR;
pub const PLUGINS_DATA_DIR: &str = "plugins/data";
const AGENT_PLUGINS_DATA_DIR: &str = "agent-plugins";
use codex_core_plugin_common::installed::MAX_REMOTE_PLUGIN_ID_BYTES;
use codex_core_plugin_common::installed::REMOTE_PLUGIN_INSTALL_METADATA_FILE;
use codex_core_plugin_common::installed::REMOTE_PLUGIN_INSTALL_METADATA_SCHEMA_VERSION;
const DEFAULT_AGENT_PLUGIN_VERSION: &str = "1.0.0";

use codex_core_plugin_common::installed::RemotePluginInstallMetadata;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginInstallResult {
    pub plugin_id: PluginId,
    pub plugin_version: String,
    pub installed_path: AbsolutePathBuf,
}

#[derive(Debug, Clone)]
pub struct PluginStore {
    pub manifest_cache: Arc<ManifestCache>,
    codex_home: AbsolutePathBuf,
    root: AbsolutePathBuf,
    data_root: AbsolutePathBuf,
}

pub struct ActivePluginInstallation {
    pub plugin_id: PluginId,
    pub root: AbsolutePathBuf,
    remote_plugin_install_metadata_path: AbsolutePathBuf,
}

impl ActivePluginInstallation {
    pub fn persisted_remote_plugin_id(&self) -> Result<Option<String>, PluginStoreError> {
        read_remote_plugin_id(self.remote_plugin_install_metadata_path.as_path())
    }
}

fn read_remote_plugin_id(path: &Path) -> Result<Option<String>, PluginStoreError> {
    codex_core_plugin_common::installed::read_remote_plugin_id(path).map_err(|err| {
        match err.kind() {
            io::ErrorKind::InvalidData => PluginStoreError::Invalid(err.to_string()),
            _ => PluginStoreError::io("failed to read remote plugin install metadata", err),
        }
    })
}

#[derive(Clone, Copy)]
enum InstallManifest<'a> {
    OnDisk,
    Fallback(&'a str),
}

impl PluginStore {
    pub fn new(codex_home: PathBuf) -> Self {
        Self::try_new(codex_home)
            .unwrap_or_else(|err| panic!("plugin cache root should be absolute: {err}"))
    }

    pub fn try_new(codex_home: PathBuf) -> Result<Self, PluginStoreError> {
        let root = AbsolutePathBuf::from_absolute_path_checked(codex_home.join(PLUGINS_CACHE_DIR))
            .map_err(|err| PluginStoreError::io("failed to resolve plugin cache root", err))?;
        let data_root =
            AbsolutePathBuf::from_absolute_path_checked(codex_home.join(PLUGINS_DATA_DIR))
                .map_err(|err| PluginStoreError::io("failed to resolve plugin data root", err))?;
        let codex_home = AbsolutePathBuf::from_absolute_path_checked(codex_home)
            .map_err(|err| PluginStoreError::io("failed to resolve Codex home", err))?;

        Ok(Self {
            manifest_cache: Arc::new(ManifestCache::default()),
            codex_home,
            root,
            data_root,
        })
    }

    pub fn root(&self) -> &AbsolutePathBuf {
        &self.root
    }

    pub fn codex_home(&self) -> &AbsolutePathBuf {
        &self.codex_home
    }

    pub fn plugin_base_root(&self, plugin_id: &PluginId) -> AbsolutePathBuf {
        self.root
            .join(&plugin_id.marketplace_name)
            .join(&plugin_id.plugin_name)
    }

    pub fn plugin_root(&self, plugin_id: &PluginId, plugin_version: &str) -> AbsolutePathBuf {
        self.plugin_base_root(plugin_id).join(plugin_version)
    }

    pub fn plugin_data_root(&self, plugin_id: &PluginId) -> AbsolutePathBuf {
        self.data_root.join(format!(
            "{}-{}",
            plugin_id.plugin_name, plugin_id.marketplace_name
        ))
    }

    fn agent_plugin_data_root(&self, plugin_id: &PluginId) -> AbsolutePathBuf {
        let mut digest = Sha256::new();
        digest.update(plugin_id.marketplace_name.as_bytes());
        digest.update([0]);
        digest.update(plugin_id.plugin_name.as_bytes());
        self.data_root
            .join(AGENT_PLUGINS_DATA_DIR)
            .join(hex_prefix(&digest.finalize(), /*count*/ 32))
    }

    pub fn plugin_data_root_for_format(
        &self,
        plugin_id: &PluginId,
        manifest_format: PluginManifestFormat,
    ) -> AbsolutePathBuf {
        match manifest_format {
            PluginManifestFormat::AgentPlugin => self.agent_plugin_data_root(plugin_id),
            PluginManifestFormat::Legacy => self.plugin_data_root(plugin_id),
        }
    }

    pub fn active_plugin_version(&self, plugin_id: &PluginId) -> Option<String> {
        codex_core_plugin_common::installed::active_plugin_version(
            &self.plugin_base_root(plugin_id),
        )
    }

    pub fn active_plugin_root(&self, plugin_id: &PluginId) -> Option<AbsolutePathBuf> {
        self.active_plugin_version(plugin_id)
            .map(|plugin_version| self.plugin_root(plugin_id, &plugin_version))
    }

    pub fn active_plugin_installation(
        &self,
        plugin_id: &PluginId,
    ) -> Option<ActivePluginInstallation> {
        Some(ActivePluginInstallation {
            plugin_id: plugin_id.clone(),
            root: self.active_plugin_root(plugin_id)?,
            remote_plugin_install_metadata_path: self
                .remote_plugin_install_metadata_path(plugin_id),
        })
    }

    pub fn is_installed(&self, plugin_id: &PluginId) -> bool {
        self.active_plugin_version(plugin_id).is_some()
    }

    pub fn remote_plugin_id(
        &self,
        plugin_id: &PluginId,
    ) -> Result<Option<String>, PluginStoreError> {
        let Some(installation) = self.active_plugin_installation(plugin_id) else {
            return Ok(None);
        };
        installation.persisted_remote_plugin_id()
    }

    pub fn write_remote_plugin_id(
        &self,
        plugin_id: &PluginId,
        remote_plugin_id: &str,
    ) -> Result<(), PluginStoreError> {
        if !self.is_installed(plugin_id) {
            return Err(PluginStoreError::Invalid(format!(
                "cannot write remote identity for uninstalled plugin `{}`",
                plugin_id.as_key()
            )));
        }
        Self::write_remote_plugin_install_metadata(
            self.plugin_base_root(plugin_id).as_path(),
            remote_plugin_id,
        )
    }

    fn write_remote_plugin_install_metadata(
        root: &Path,
        remote_plugin_id: &str,
    ) -> Result<(), PluginStoreError> {
        let remote_plugin_id = remote_plugin_id.trim();
        if remote_plugin_id.is_empty() {
            return Err(PluginStoreError::Invalid(
                "invalid remote plugin install metadata: remote plugin id must not be blank"
                    .to_string(),
            ));
        }
        if remote_plugin_id.len() > MAX_REMOTE_PLUGIN_ID_BYTES {
            return Err(PluginStoreError::Invalid(
                "remote plugin ID exceeds its byte limit".into(),
            ));
        }
        let path = root.join(REMOTE_PLUGIN_INSTALL_METADATA_FILE);
        let mut contents = serde_json::to_vec_pretty(&RemotePluginInstallMetadata {
            schema_version: REMOTE_PLUGIN_INSTALL_METADATA_SCHEMA_VERSION,
            remote_plugin_id: remote_plugin_id.to_string(),
        })
        .map_err(|err| {
            PluginStoreError::Invalid(format!(
                "failed to serialize remote plugin install metadata: {err}"
            ))
        })?;
        contents.push(b'\n');
        let mut temporary = tempfile::NamedTempFile::new_in(root).map_err(|err| {
            PluginStoreError::io(
                "failed to create temporary remote plugin install metadata",
                err,
            )
        })?;
        temporary.write_all(&contents).map_err(|err| {
            PluginStoreError::io("failed to write remote plugin install metadata", err)
        })?;
        temporary.as_file_mut().flush().map_err(|err| {
            PluginStoreError::io("failed to flush remote plugin install metadata", err)
        })?;
        temporary.persist(path.as_path()).map_err(|err| {
            PluginStoreError::io(
                "failed to persist remote plugin install metadata",
                err.error,
            )
        })?;
        Ok(())
    }

    pub fn install(
        &self,
        source_path: AbsolutePathBuf,
        plugin_id: PluginId,
    ) -> Result<PluginInstallResult, PluginStoreError> {
        self.install_with_manifest(source_path, plugin_id, InstallManifest::OnDisk)
    }

    pub fn install_with_fallback_manifest(
        &self,
        source_path: AbsolutePathBuf,
        plugin_id: PluginId,
        manifest_contents: &str,
    ) -> Result<PluginInstallResult, PluginStoreError> {
        self.install_with_manifest(
            source_path,
            plugin_id,
            InstallManifest::Fallback(manifest_contents),
        )
    }

    pub fn install_with_version(
        &self,
        source_path: AbsolutePathBuf,
        plugin_id: PluginId,
        plugin_version: String,
    ) -> Result<PluginInstallResult, PluginStoreError> {
        self.install_with_version_and_manifest(
            source_path,
            plugin_id,
            plugin_version,
            InstallManifest::OnDisk,
            /*remote_plugin_id*/ None,
        )
    }

    pub(crate) fn install_remote(
        &self,
        source_path: AbsolutePathBuf,
        plugin_id: PluginId,
        plugin_version: String,
        remote_plugin_id: &str,
    ) -> Result<PluginInstallResult, PluginStoreError> {
        self.install_with_version_and_manifest(
            source_path,
            plugin_id,
            plugin_version,
            InstallManifest::OnDisk,
            Some(remote_plugin_id),
        )
    }

    pub fn install_with_version_and_fallback_manifest(
        &self,
        source_path: AbsolutePathBuf,
        plugin_id: PluginId,
        plugin_version: String,
        manifest_contents: &str,
    ) -> Result<PluginInstallResult, PluginStoreError> {
        self.install_with_version_and_manifest(
            source_path,
            plugin_id,
            plugin_version,
            InstallManifest::Fallback(manifest_contents),
            /*remote_plugin_id*/ None,
        )
    }

    fn install_with_manifest(
        &self,
        source_path: AbsolutePathBuf,
        plugin_id: PluginId,
        manifest: InstallManifest<'_>,
    ) -> Result<PluginInstallResult, PluginStoreError> {
        let manifest = resolve_install_manifest(source_path.as_path(), manifest);
        let plugin_version = plugin_version_for_install_manifest(source_path.as_path(), manifest)?;
        self.install_with_version_and_manifest(
            source_path,
            plugin_id,
            plugin_version,
            manifest,
            /*remote_plugin_id*/ None,
        )
    }

    fn install_with_version_and_manifest(
        &self,
        source_path: AbsolutePathBuf,
        plugin_id: PluginId,
        plugin_version: String,
        manifest: InstallManifest<'_>,
        remote_plugin_id: Option<&str>,
    ) -> Result<PluginInstallResult, PluginStoreError> {
        if !source_path.as_path().is_dir() {
            return Err(PluginStoreError::Invalid(format!(
                "plugin source path is not a directory: {}",
                source_path.display()
            )));
        }

        let manifest = resolve_install_manifest(source_path.as_path(), manifest);
        let plugin_name = plugin_name_for_source(source_path.as_path(), manifest)?;
        if plugin_name != plugin_id.plugin_name {
            return Err(PluginStoreError::Invalid(format!(
                "plugin.json name `{plugin_name}` does not match marketplace plugin name `{}`",
                plugin_id.plugin_name
            )));
        }
        validate_plugin_version_segment(&plugin_version).map_err(PluginStoreError::Invalid)?;
        let installed_path = self.plugin_root(&plugin_id, &plugin_version);
        replace_plugin_root_atomically(
            source_path.as_path(),
            self.plugin_base_root(&plugin_id).as_path(),
            &plugin_version,
            manifest,
            remote_plugin_id,
        )?;

        Ok(PluginInstallResult {
            plugin_id,
            plugin_version,
            installed_path,
        })
    }

    pub fn uninstall(&self, plugin_id: &PluginId) -> Result<(), PluginStoreError> {
        let root = self.plugin_base_root(plugin_id);
        if !root
            .as_path()
            .try_exists()
            .map_err(|err| PluginStoreError::io("failed to inspect plugin cache entry", err))?
        {
            return Ok(());
        }
        let removed = self.detach_plugin(plugin_id)?;
        if let Err(err) = removed.close() {
            tracing::warn!(%err, "failed to clean up removed plugin files");
        }
        Ok(())
    }

    // Move the bundle and receipt out of all marketplaces before deleting either.
    fn detach_plugin(&self, plugin_id: &PluginId) -> Result<tempfile::TempDir, PluginStoreError> {
        let removed = tempfile::Builder::new()
            .prefix(".plugin-remove-")
            .tempdir_in(self.root.as_path())
            .map_err(|err| {
                PluginStoreError::io("failed to create plugin removal directory", err)
            })?;
        fs::rename(
            self.plugin_base_root(plugin_id).as_path(),
            removed.path().join("entry"),
        )
        .map_err(|err| PluginStoreError::io("failed to detach plugin cache entry", err))?;
        Ok(removed)
    }

    fn remote_plugin_install_metadata_path(&self, plugin_id: &PluginId) -> AbsolutePathBuf {
        self.plugin_base_root(plugin_id)
            .join(REMOTE_PLUGIN_INSTALL_METADATA_FILE)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum PluginStoreError {
    #[error("{context}: {source}")]
    Io {
        context: &'static str,
        #[source]
        source: io::Error,
    },

    #[error("{0}")]
    Invalid(String),
}

impl PluginStoreError {
    fn io(context: &'static str, source: io::Error) -> Self {
        Self::Io { context, source }
    }

    pub fn sub_error_type(&self) -> Option<String> {
        match self {
            Self::Io { context, .. } => Some(error_context_sub_error_type(context)),
            Self::Invalid(_) => None,
        }
    }
}

pub fn error_context_sub_error_type(context: &str) -> String {
    context.to_ascii_lowercase().replace(' ', "_")
}

pub fn plugin_version_for_source(source_path: &Path) -> Result<String, PluginStoreError> {
    plugin_version_for_install_manifest(source_path, InstallManifest::OnDisk)
}

pub fn plugin_version_for_source_with_fallback_manifest(
    source_path: &Path,
    manifest_contents: &str,
) -> Result<String, PluginStoreError> {
    let manifest =
        resolve_install_manifest(source_path, InstallManifest::Fallback(manifest_contents));
    plugin_version_for_install_manifest(source_path, manifest)
}

fn resolve_install_manifest<'a>(
    source_path: &Path,
    manifest: InstallManifest<'a>,
) -> InstallManifest<'a> {
    // A real plugin manifest always wins. The fallback only fills the gap for marketplace
    // sources that cannot be changed in place because they may be user-owned directories.
    match manifest {
        InstallManifest::Fallback(_) if find_plugin_manifest_path(source_path).is_some() => {
            InstallManifest::OnDisk
        }
        manifest => manifest,
    }
}

fn plugin_version_for_install_manifest(
    source_path: &Path,
    manifest: InstallManifest<'_>,
) -> Result<String, PluginStoreError> {
    let (plugin_version, is_agent_plugin) =
        plugin_manifest_version_for_source(source_path, manifest)?;
    let plugin_version = plugin_version.unwrap_or_else(|| {
        if is_agent_plugin {
            DEFAULT_AGENT_PLUGIN_VERSION.to_string()
        } else {
            DEFAULT_PLUGIN_VERSION.to_string()
        }
    });
    match validate_plugin_version_segment(&plugin_version) {
        Ok(()) => Ok(plugin_version),
        Err(_) if is_agent_plugin => {
            let digest = Sha256::digest(plugin_version.as_bytes());
            Ok(format!(
                "agent-plugins-{}",
                hex_prefix(&digest, /*count*/ 12)
            ))
        }
        Err(message) => Err(PluginStoreError::Invalid(message)),
    }
}

fn hex_prefix(bytes: &[u8], count: usize) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(count.saturating_mul(2));
    for byte in bytes.iter().take(count) {
        output.push(HEX[usize::from(byte >> 4)] as char);
        output.push(HEX[usize::from(byte & 0x0f)] as char);
    }
    output
}

pub fn validate_plugin_version_segment(plugin_version: &str) -> Result<(), String> {
    codex_core_plugin_common::installed::validate_plugin_version_segment(plugin_version)
}

fn plugin_manifest_for_source(
    source_path: &Path,
    manifest: InstallManifest<'_>,
) -> Result<PluginManifest, PluginStoreError> {
    match manifest {
        InstallManifest::OnDisk => load_plugin_manifest(source_path)
            .ok_or_else(|| PluginStoreError::Invalid("missing or invalid plugin.json".to_string())),
        InstallManifest::Fallback(contents) => parse_plugin_manifest(
            source_path,
            &source_path.join(".codex-plugin/plugin.json"),
            contents,
        )
        .map_err(|err| PluginStoreError::Invalid(format!("failed to parse plugin.json: {err}"))),
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPluginManifestVersion {
    #[serde(default)]
    version: Option<JsonValue>,
}

fn plugin_manifest_version_for_source(
    source_path: &Path,
    manifest: InstallManifest<'_>,
) -> Result<(Option<String>, bool), PluginStoreError> {
    let contents = match manifest {
        InstallManifest::OnDisk => {
            let manifest_path = find_plugin_manifest_path(source_path)
                .ok_or_else(|| PluginStoreError::Invalid("missing plugin.json".to_string()))?;
            fs::read_to_string(&manifest_path)
                .map_err(|err| PluginStoreError::io("failed to read plugin.json", err))?
        }
        InstallManifest::Fallback(contents) => contents.to_string(),
    };
    let is_agent_plugin =
        agent_plugin_schema_status(&contents) == AgentPluginSchemaStatus::Supported;
    let manifest: RawPluginManifestVersion = serde_json::from_str(&contents)
        .map_err(|err| PluginStoreError::Invalid(format!("failed to parse plugin.json: {err}")))?;
    let Some(version) = manifest.version else {
        return Ok((None, is_agent_plugin));
    };
    let Some(version) = version.as_str() else {
        return Err(PluginStoreError::Invalid(
            "invalid plugin version in plugin.json: expected string".to_string(),
        ));
    };
    if is_agent_plugin {
        let version = version.trim();
        return Ok(((!version.is_empty()).then(|| version.to_string()), true));
    }
    let version = version.trim();
    if version.is_empty() {
        return Err(PluginStoreError::Invalid(
            "invalid plugin version in plugin.json: must not be blank".to_string(),
        ));
    }
    Ok((Some(version.to_string()), false))
}

fn plugin_name_for_source(
    source_path: &Path,
    manifest: InstallManifest<'_>,
) -> Result<String, PluginStoreError> {
    let manifest = plugin_manifest_for_source(source_path, manifest)?;

    let plugin_name = manifest.name;
    validate_plugin_segment(&plugin_name, "plugin name")
        .map_err(PluginStoreError::Invalid)
        .map(|_| plugin_name)
}

fn replace_plugin_root_atomically(
    source: &Path,
    target_root: &Path,
    plugin_version: &str,
    manifest: InstallManifest<'_>,
    remote_plugin_id: Option<&str>,
) -> Result<(), PluginStoreError> {
    let Some(parent) = target_root.parent() else {
        return Err(PluginStoreError::Invalid(format!(
            "plugin cache path has no parent: {}",
            target_root.display()
        )));
    };

    fs::create_dir_all(parent)
        .map_err(|err| PluginStoreError::io("failed to create plugin cache directory", err))?;

    let Some(plugin_dir_name) = target_root.file_name() else {
        return Err(PluginStoreError::Invalid(format!(
            "plugin cache path has no directory name: {}",
            target_root.display()
        )));
    };
    let staged_dir = tempfile::Builder::new()
        .prefix("plugin-install-")
        .tempdir_in(parent)
        .map_err(|err| {
            PluginStoreError::io("failed to create temporary plugin cache directory", err)
        })?;
    let staged_root = staged_dir.path().join(plugin_dir_name);
    let staged_version_root = staged_root.join(plugin_version);
    let (source_manifest_relative_path, source_manifest_contents) = match manifest {
        InstallManifest::OnDisk => {
            let manifest_path = find_plugin_manifest_path(source)
                .ok_or_else(|| PluginStoreError::Invalid("missing plugin.json".to_string()))?;
            let relative_path = manifest_path
                .strip_prefix(source)
                .map_err(|_| {
                    PluginStoreError::Invalid(
                        "plugin manifest is outside the plugin source".to_string(),
                    )
                })?
                .to_path_buf();
            let contents = fs::read(&manifest_path)
                .map_err(|err| PluginStoreError::io("failed to read plugin.json", err))?;
            (relative_path, contents)
        }
        InstallManifest::Fallback(contents) => (
            PathBuf::from(".codex-plugin/plugin.json"),
            contents.as_bytes().to_vec(),
        ),
    };
    copy_dir_recursive(source, &staged_version_root)?;
    if let InstallManifest::Fallback(contents) = manifest {
        // Inject the generated manifest into Store's existing atomic copy so install does not
        // mutate the original source or require a second staging directory.
        let manifest_path = staged_version_root.join(".codex-plugin/plugin.json");
        let Some(manifest_parent) = manifest_path.parent() else {
            return Err(PluginStoreError::Invalid(
                "plugin manifest path has no parent".to_string(),
            ));
        };
        fs::create_dir_all(manifest_parent).map_err(|err| {
            PluginStoreError::io("failed to create plugin manifest directory", err)
        })?;
        fs::write(&manifest_path, contents)
            .map_err(|err| PluginStoreError::io("failed to write fallback plugin manifest", err))?;
    }
    let staged_manifest_path =
        find_plugin_manifest_path(&staged_version_root).ok_or_else(|| {
            PluginStoreError::Invalid(
                "plugin manifest is missing after installation staging".to_string(),
            )
        })?;
    if staged_manifest_path != staged_version_root.join(&source_manifest_relative_path) {
        return Err(PluginStoreError::Invalid(
            "plugin manifest changed during installation staging".to_string(),
        ));
    }
    let staged_manifest_contents = fs::read(&staged_manifest_path)
        .map_err(|err| PluginStoreError::io("failed to read staged plugin.json", err))?;
    if staged_manifest_contents != source_manifest_contents {
        return Err(PluginStoreError::Invalid(
            "plugin manifest contents changed during installation staging".to_string(),
        ));
    }
    let is_agent_plugin = fs::read_to_string(staged_version_root.join("plugin.json"))
        .ok()
        .is_some_and(|contents| {
            agent_plugin_schema_status(&contents) == AgentPluginSchemaStatus::Supported
        });
    if !is_agent_plugin && let Err(err) = migrate_plugin_commands(&staged_version_root) {
        tracing::warn!(%err, "failed to migrate plugin commands into skills");
    }

    let target_version_root = target_root.join(plugin_version);
    let receipt = target_root.join(REMOTE_PLUGIN_INSTALL_METADATA_FILE);
    // Local upgrades can move just the new version into place.
    if remote_plugin_id.is_none()
        && target_root.exists()
        && !target_version_root.exists()
        && !receipt.is_symlink()
        && read_remote_plugin_id(&receipt).is_ok_and(|cached| cached.is_none())
    {
        fs::rename(&staged_version_root, &target_version_root).map_err(|err| {
            PluginStoreError::io("failed to activate updated plugin cache version", err)
        })?;
        remove_old_plugin_versions(target_root, plugin_version)?;
        return Ok(());
    }

    if let Some(remote_plugin_id) = remote_plugin_id {
        PluginStore::write_remote_plugin_install_metadata(&staged_root, remote_plugin_id)?;
    }

    if target_root.exists() {
        let backup_dir = tempfile::Builder::new()
            .prefix("plugin-backup-")
            .tempdir_in(parent)
            .map_err(|err| {
                PluginStoreError::io("failed to create plugin cache backup directory", err)
            })?;
        let backup_root = backup_dir.path().join(plugin_dir_name);
        fs::rename(target_root, &backup_root)
            .map_err(|err| PluginStoreError::io("failed to back up plugin cache entry", err))?;

        if let Err(err) = fs::rename(&staged_root, target_root) {
            let rollback_result = fs::rename(&backup_root, target_root);
            return match rollback_result {
                Ok(()) => Err(PluginStoreError::io(
                    "failed to activate updated plugin cache entry",
                    err,
                )),
                Err(rollback_err) => {
                    let backup_path = backup_dir.keep().join(plugin_dir_name);
                    Err(PluginStoreError::Invalid(format!(
                        "failed to activate updated plugin cache entry at {}: {err}; failed to restore previous cache entry (left at {}): {rollback_err}",
                        target_root.display(),
                        backup_path.display()
                    )))
                }
            };
        }
    } else {
        fs::rename(&staged_root, target_root)
            .map_err(|err| PluginStoreError::io("failed to activate plugin cache entry", err))?;
    }

    Ok(())
}

fn remove_old_plugin_versions(
    target_root: &Path,
    plugin_version: &str,
) -> Result<(), PluginStoreError> {
    let Ok(entries) = fs::read_dir(target_root) else {
        return Ok(());
    };

    for entry in entries.filter_map(Result::ok) {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        let Ok(version) = entry.file_name().into_string() else {
            continue;
        };
        if version == plugin_version || validate_plugin_version_segment(&version).is_err() {
            continue;
        }

        if fs::remove_dir_all(entry.path()).is_err()
            && old_plugin_version_would_stay_active(&version, plugin_version)
        {
            return Err(PluginStoreError::Invalid(format!(
                "failed to activate updated plugin cache version `{plugin_version}` while `{version}` remains active"
            )));
        }
    }

    Ok(())
}

fn old_plugin_version_would_stay_active(old_version: &str, new_version: &str) -> bool {
    old_version == DEFAULT_PLUGIN_VERSION
        || compare_plugin_versions(old_version, new_version).is_gt()
}

fn compare_plugin_versions(left: &str, right: &str) -> Ordering {
    codex_core_plugin_common::installed::compare_plugin_versions(left, right)
}

fn copy_dir_recursive(source: &Path, target: &Path) -> Result<(), PluginStoreError> {
    fs::create_dir_all(target)
        .map_err(|err| PluginStoreError::io("failed to create plugin target directory", err))?;

    for entry in fs::read_dir(source)
        .map_err(|err| PluginStoreError::io("failed to read plugin source directory", err))?
    {
        let entry =
            entry.map_err(|err| PluginStoreError::io("failed to enumerate plugin source", err))?;
        let source_path = entry.path();
        let target_path = target.join(entry.file_name());
        let file_type = entry
            .file_type()
            .map_err(|err| PluginStoreError::io("failed to inspect plugin source entry", err))?;

        if file_type.is_dir() {
            copy_dir_recursive(&source_path, &target_path)?;
        } else if file_type.is_file() {
            fs::copy(&source_path, &target_path)
                .map_err(|err| PluginStoreError::io("failed to copy plugin file", err))?;
        }
    }

    Ok(())
}

#[cfg(test)]
#[path = "store_tests.rs"]
mod tests;
