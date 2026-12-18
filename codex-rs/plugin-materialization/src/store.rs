mod writer;
pub use writer::RemoteCacheGate;
pub use writer::RemoteCacheWriter;

use crate::command_migration::migrate_plugin_commands;
use crate::manifest::LoadedPluginManifest;
use crate::manifest::ManifestCache;
use crate::manifest::PluginManifestFormat;
use crate::manifest::load_plugin_manifest_with_format;
use crate::manifest::parse_plugin_manifest;
use crate::remote::is_valid_remote_plugin_id;
use codex_core_plugin_common::installed::active_plugin_version;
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
use tempfile::TempDir;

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
pub(crate) enum InstallManifest<'a> {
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
        active_plugin_version(&self.plugin_base_root(plugin_id))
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

    pub(crate) fn write_remote_plugin_install_metadata(
        root: &Path,
        remote_plugin_id: &str,
    ) -> Result<(), PluginStoreError> {
        let temporary = Self::stage_remote_plugin_install_metadata(root, remote_plugin_id)?;
        temporary
            .persist(root.join(REMOTE_PLUGIN_INSTALL_METADATA_FILE))
            .map_err(|err| {
                PluginStoreError::io(
                    "failed to persist remote plugin install metadata",
                    err.error,
                )
            })?;
        Ok(())
    }

    pub(crate) fn backfill_remote_plugin_id(
        &self,
        id: &PluginId,
        version: &str,
        remote_id: &str,
    ) -> Result<(), PluginStoreError> {
        let root = self
            .plugin_base_root(id)
            .as_path()
            .canonicalize()
            .map_err(|err| {
                PluginStoreError::io("failed to resolve plugin for receipt backfill", err)
            })?;
        let current = PluginStoreEntryState::read(&root)?;
        if current.matches_remote_release(&root, id, remote_id, version)? {
            return Ok(());
        }
        if !matches!(&current, PluginStoreEntryState::MissingReceipt { version: local } if local == version)
        {
            return Err(PluginStoreError::Invalid(
                "plugin changed before receipt backfill".into(),
            ));
        }
        validated_install_manifest(&root.join(version), InstallManifest::OnDisk, id)?;
        let temporary = Self::stage_remote_plugin_install_metadata(root.as_path(), remote_id)?;
        let receipt = root.join(REMOTE_PLUGIN_INSTALL_METADATA_FILE);
        let Err(err) = temporary.persist_noclobber(receipt) else {
            return Ok(());
        };
        if let Ok(current) = PluginStoreEntryState::read(&root)
            && current.matches_remote_release(&root, id, remote_id, version)?
        {
            return Ok(());
        }
        Err(PluginStoreError::io(
            "failed to backfill remote plugin identity",
            err.error,
        ))
    }

    fn stage_remote_plugin_install_metadata(
        root: &Path,
        remote_plugin_id: &str,
    ) -> Result<tempfile::NamedTempFile, PluginStoreError> {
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
        Ok(temporary)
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
        self.install_with_version_and_manifest(source_path, plugin_id, plugin_version, manifest)
    }

    fn install_with_version_and_manifest(
        &self,
        source_path: AbsolutePathBuf,
        plugin_id: PluginId,
        plugin_version: String,
        manifest: InstallManifest<'_>,
    ) -> Result<PluginInstallResult, PluginStoreError> {
        if !source_path.as_path().is_dir() {
            return Err(PluginStoreError::Invalid(format!(
                "plugin source path is not a directory: {}",
                source_path.display()
            )));
        }

        let manifest = resolve_install_manifest(source_path.as_path(), manifest);
        validated_install_manifest(source_path.as_path(), manifest, &plugin_id)?;
        validate_plugin_version_segment(&plugin_version).map_err(PluginStoreError::Invalid)?;
        let installed_path = self.plugin_root(&plugin_id, &plugin_version);
        replace_local_plugin_root(
            source_path.as_path(),
            self.plugin_base_root(&plugin_id).as_path(),
            &plugin_version,
            manifest,
        )?;

        Ok(PluginInstallResult {
            plugin_id,
            plugin_version,
            installed_path,
        })
    }

    pub fn uninstall(&self, plugin_id: &PluginId) -> Result<(), PluginStoreError> {
        if let Some(root) = self.existing_plugin_root(plugin_id)? {
            cleanup_backup(detach(root.as_path(), self.root.as_path())?);
        }
        Ok(())
    }

    pub fn uninstall_remote(&self, plugin_id: &PluginId) -> Result<(), PluginStoreError> {
        if let Some(root) = self.existing_plugin_root(plugin_id)? {
            let staging = staging_dir(self.root.as_path())?;
            cleanup_backup(detach(root.as_path(), &staging)?);
        }
        Ok(())
    }

    fn existing_plugin_root(
        &self,
        plugin_id: &PluginId,
    ) -> Result<Option<AbsolutePathBuf>, PluginStoreError> {
        let root = self.plugin_base_root(plugin_id);
        let exists = root
            .as_path()
            .try_exists()
            .map_err(|err| PluginStoreError::io("failed to inspect plugin cache entry", err))?;
        Ok(exists.then_some(root))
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
    pub(crate) fn io(context: &'static str, source: io::Error) -> Self {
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
) -> Result<LoadedPluginManifest, PluginStoreError> {
    match manifest {
        InstallManifest::OnDisk => load_plugin_manifest_with_format(source_path)
            .ok_or_else(|| PluginStoreError::Invalid("missing or invalid plugin.json".to_string())),
        InstallManifest::Fallback(contents) => parse_plugin_manifest(
            source_path,
            &source_path.join(".codex-plugin/plugin.json"),
            contents,
        )
        .map(|manifest| LoadedPluginManifest {
            manifest,
            format: PluginManifestFormat::Legacy,
        })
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

pub(crate) fn validated_install_manifest(
    source: &Path,
    manifest: InstallManifest<'_>,
    plugin_id: &PluginId,
) -> Result<LoadedPluginManifest, PluginStoreError> {
    let loaded = plugin_manifest_for_source(source, manifest)?;
    let name = &loaded.manifest.name;
    validate_plugin_segment(name, "plugin name").map_err(PluginStoreError::Invalid)?;
    if name != &plugin_id.plugin_name {
        return Err(PluginStoreError::Invalid(format!(
            "plugin.json name `{name}` does not match marketplace plugin name `{}`",
            plugin_id.plugin_name
        )));
    }
    Ok(loaded)
}

pub(crate) fn migrate_staged_commands(staged_version_root: &Path) {
    let is_agent_plugin = fs::read_to_string(staged_version_root.join("plugin.json"))
        .ok()
        .is_some_and(|contents| {
            agent_plugin_schema_status(&contents) == AgentPluginSchemaStatus::Supported
        });
    if !is_agent_plugin && let Err(err) = migrate_plugin_commands(staged_version_root) {
        tracing::warn!(%err, "failed to migrate plugin commands into skills");
    }
}

/// Install a marketplace plugin from a local source directory.
fn replace_local_plugin_root(
    source: &Path,
    target_root: &Path,
    plugin_version: &str,
    manifest: InstallManifest<'_>,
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
        .prefix(".plugin-install-")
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
    migrate_staged_commands(&staged_version_root);

    let target_version_root = target_root.join(plugin_version);
    let receipt = target_root.join(REMOTE_PLUGIN_INSTALL_METADATA_FILE);
    // Local upgrades can move just the new version into place.
    if target_root.exists()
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

    let backup = if target_root.exists() {
        Some(detach(target_root, parent)?)
    } else {
        None
    };
    if let Some(backup) = replace_plugin_root(target_root, backup, RootChange::Local(&staged_root))?
    {
        cleanup_backup(backup);
    }
    Ok(())
}

/// A complete bundle and receipt ready to move into the cache.
pub(crate) struct StagedBundle {
    pub(crate) hook_root: Option<AbsolutePathBuf>,
    pub(crate) directory: TempDir,
    pub(crate) id: PluginId,
    pub(crate) remote_id: String,
    pub(crate) version: String,
}

pub(crate) enum RemoteReplacement {
    Applied(Option<TempDir>),
    SameReleaseInstalled,
}

/// Replace a Plugin Service bundle, or remove it when `staged` is `None`.
pub(crate) fn replace_remote_plugin_root(
    live: &Path,
    staged: Option<&StagedBundle>,
    before: &PluginStoreEntryState,
) -> Result<RemoteReplacement, PluginStoreError> {
    let entry = staged.map(|bundle| bundle.directory.path().join("entry"));
    let replace = || {
        if (staged.is_none() && *before == PluginStoreEntryState::Absent)
            || PluginStoreEntryState::read(live)? != *before
        {
            return Err(PluginStoreError::Invalid(
                "plugin cache entry changed or is locally owned".into(),
            ));
        }
        let parent = live
            .parent()
            .ok_or_else(|| PluginStoreError::Invalid("invalid plugin cache root".into()))?;
        let cache = parent
            .parent()
            .ok_or_else(|| PluginStoreError::Invalid("invalid plugin cache root".into()))?;
        // Recheck the staging root before publication even on first install.
        let staging = staging_dir(cache)?;
        let backup = if *before == PluginStoreEntryState::Absent {
            fs::create_dir_all(parent)
                .map_err(|e| PluginStoreError::io("failed to create plugin cache directory", e))?;
            None
        } else {
            Some(detach(live, &staging)?)
        };
        let change = RootChange::Remote {
            staged: entry.as_deref(),
            before,
        };
        replace_plugin_root(live, backup, change)
    };

    let error = match replace() {
        Ok(backup) => return Ok(RemoteReplacement::Applied(backup)),
        Err(error) => error,
    };
    if let Some(bundle) = staged
        && let Ok(current) = PluginStoreEntryState::read(live)
        && current != *before
        && current.matches_remote_release(live, &bundle.id, &bundle.remote_id, &bundle.version)?
    {
        return Ok(RemoteReplacement::SameReleaseInstalled);
    }
    Err(error)
}

/// Discovery walks the cache. Temporary directories must not disappear underneath that walk.
pub(crate) fn staging_dir(cache: &Path) -> Result<PathBuf, PluginStoreError> {
    let staging = cache.with_file_name(".remote-plugin-install-staging");
    fs::create_dir_all(&staging)
        .map_err(|e| PluginStoreError::io("failed to create plugin staging directory", e))?;
    if !staging.symlink_metadata().is_ok_and(|meta| meta.is_dir()) {
        return Err(PluginStoreError::Invalid(
            "unsafe plugin staging directory".into(),
        ));
    }
    Ok(staging)
}

fn detach(live: &Path, backup_parent: &Path) -> Result<TempDir, PluginStoreError> {
    let backup = tempfile::Builder::new()
        .prefix(".plugin-backup-")
        .tempdir_in(backup_parent)
        .map_err(|e| PluginStoreError::io("failed to create plugin backup", e))?;
    fs::rename(live, backup.path().join("entry"))
        .map_err(|e| PluginStoreError::io("failed to detach plugin cache entry", e))?;
    Ok(backup)
}

enum RootChange<'a> {
    Local(&'a Path),
    Remote {
        staged: Option<&'a Path>,
        before: &'a PluginStoreEntryState,
    },
}

fn replace_plugin_root(
    live: &Path,
    backup: Option<TempDir>,
    change: RootChange<'_>,
) -> Result<Option<TempDir>, PluginStoreError> {
    let (staged, expected_remote) = match change {
        RootChange::Local(staged) => (Some(staged), None),
        RootChange::Remote { staged, before } => (staged, Some(before)),
    };
    let changed = expected_remote
        .zip(backup.as_ref())
        .is_some_and(|(before, dir)| {
            dir.path().is_symlink()
                || !PluginStoreEntryState::read(&dir.path().join("entry"))
                    .is_ok_and(|entry| entry == *before)
        });
    let result = if changed {
        Err(PluginStoreError::Invalid(
            "detached plugin cache entry changed".into(),
        ))
    } else if let Some(staged) = staged {
        fs::rename(staged, live)
            .map_err(|e| PluginStoreError::io("failed to activate plugin cache entry", e))
    } else {
        Ok(())
    };
    let Err(error) = result else {
        return Ok(backup);
    };
    let Some(backup) = backup else {
        return Err(error);
    };
    if let Err(restore) = fs::rename(backup.path().join("entry"), live) {
        let saved = backup.keep().join("entry");
        tracing::warn!(path = %saved.display(), %restore, "plugin backup preserved for recovery");
        return Err(PluginStoreError::Invalid(format!(
            "{error}. Could not restore previous entry (saved at {}): {restore}",
            saved.display()
        )));
    }
    cleanup_backup(backup);
    Err(error)
}

pub(crate) fn cleanup_backup(backup: TempDir) {
    if let Err(err) = backup.close() {
        tracing::warn!(%err, "failed to clean up detached plugin files");
    }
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

#[derive(Debug, PartialEq)]
pub(crate) enum PluginStoreEntryState {
    Absent,
    Symlink { target: PathBuf },
    Remote { id: String, version: Option<String> },
    MissingReceipt { version: String },
    Replaceable { version: Option<String> },
}

impl PluginStoreEntryState {
    pub(super) fn matches_remote_release(
        &self,
        root: &Path,
        plugin_id: &PluginId,
        remote_id: &str,
        version: &str,
    ) -> Result<bool, PluginStoreError> {
        if !matches!(
            self,
            Self::Remote { id, version: Some(local) } if id == remote_id && local == version
        ) {
            return Ok(false);
        }
        validated_install_manifest(&root.join(version), InstallManifest::OnDisk, plugin_id)?;
        Ok(true)
    }

    pub(crate) fn read(root: &Path) -> Result<Self, PluginStoreError> {
        if root
            .parent()
            .is_some_and(|parent| parent.is_symlink() && !parent.is_dir())
        {
            return Err(PluginStoreError::Invalid(
                "invalid plugin marketplace link".into(),
            ));
        }
        match root.symlink_metadata() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::Absent),
            Err(e) => {
                return Err(PluginStoreError::io(
                    "failed to inspect plugin cache entry",
                    e,
                ));
            }
            Ok(meta) if meta.is_symlink() => {
                let target = fs::read_link(root)
                    .map_err(|e| PluginStoreError::io("failed to read plugin cache link", e))?;
                return Ok(Self::Symlink { target });
            }
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => {
                return Err(PluginStoreError::Invalid(
                    "plugin cache entry is not a directory".into(),
                ));
            }
        }
        let root = AbsolutePathBuf::from_absolute_path_checked(root)
            .map_err(|err| PluginStoreError::Invalid(err.to_string()))?;
        let receipt_path = root.join(REMOTE_PLUGIN_INSTALL_METADATA_FILE);
        let receipt = read_remote_plugin_id(receipt_path.as_path());
        Ok(match (receipt, active_plugin_version(&root)) {
            (Ok(Some(id)), version) if is_valid_remote_plugin_id(&id) => {
                Self::Remote { id, version }
            }
            (Ok(None), Some(version)) => Self::MissingReceipt { version },
            (Err(PluginStoreError::Io { context, source }), _)
                if source.kind() != io::ErrorKind::PermissionDenied
                    && !receipt_path.as_path().is_symlink() =>
            {
                return Err(PluginStoreError::io(context, source));
            }
            (_, version) => Self::Replaceable { version },
        })
    }
}

#[cfg(test)]
#[path = "store_tests.rs"]
mod tests;
