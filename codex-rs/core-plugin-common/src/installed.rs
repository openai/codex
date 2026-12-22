//! Read-only installed-version selection and persisted installation identity.

use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path::RegularFileMode;
use codex_utils_path::open_regular_file;
use semver::Version;
use serde::Deserialize;
use serde::Serialize;
use std::cmp::Ordering;
use std::fs;
use std::io;
use std::io::Read;
use std::path::Path;

pub const DEFAULT_PLUGIN_VERSION: &str = "local";
pub const PLUGINS_CACHE_DIR: &str = "plugins/cache";
pub const REMOTE_PLUGIN_STAGING_DIR: &str = ".remote-plugin-install-staging";
pub const REMOTE_PLUGIN_INSTALL_METADATA_FILE: &str = ".codex-remote-plugin-install.json";
pub const REMOTE_PLUGIN_INSTALL_METADATA_SCHEMA_VERSION: u8 = 1;

#[derive(Debug, Deserialize, Serialize)]
pub struct RemotePluginInstallMetadata {
    pub schema_version: u8,
    pub remote_plugin_id: String,
}

pub fn validate_plugin_version_segment(plugin_version: &str) -> Result<(), String> {
    if plugin_version.is_empty() {
        return Err("invalid plugin version: must not be empty".to_string());
    }
    if matches!(plugin_version, "." | "..") {
        return Err("invalid plugin version: path traversal is not allowed".to_string());
    }
    if !plugin_version
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | '+'))
    {
        return Err(
            "invalid plugin version: only ASCII letters, digits, `.`, `+`, `_`, and `-` are allowed"
                .to_string(),
        );
    }
    Ok(())
}

pub fn compare_plugin_versions(left: &str, right: &str) -> Ordering {
    match (Version::parse(left), Version::parse(right)) {
        (Ok(left), Ok(right)) => left.cmp(&right),
        _ => left.cmp(right),
    }
}

pub fn active_plugin_version(plugin_base_root: &AbsolutePathBuf) -> Option<String> {
    let mut discovered_versions = fs::read_dir(plugin_base_root.as_path())
        .ok()?
        .filter_map(Result::ok)
        .filter_map(|entry| {
            entry.file_type().ok().filter(std::fs::FileType::is_dir)?;
            entry.file_name().into_string().ok()
        })
        .filter(|version| validate_plugin_version_segment(version).is_ok())
        .collect::<Vec<_>>();
    discovered_versions.sort_unstable_by(|left, right| compare_plugin_versions(left, right));
    if discovered_versions.is_empty() {
        None
    } else if discovered_versions
        .iter()
        .any(|version| version == DEFAULT_PLUGIN_VERSION)
    {
        Some(DEFAULT_PLUGIN_VERSION.to_string())
    } else {
        discovered_versions.pop()
    }
}

/// Validates persisted installation metadata and returns its normalized remote identity.
pub fn parse_remote_plugin_id(contents: &str) -> Result<String, String> {
    let metadata: RemotePluginInstallMetadata = serde_json::from_str(contents)
        .map_err(|err| format!("failed to parse remote plugin install metadata: {err}"))?;
    if metadata.schema_version != REMOTE_PLUGIN_INSTALL_METADATA_SCHEMA_VERSION {
        return Err(format!(
            "unsupported remote plugin install metadata schema version: {}",
            metadata.schema_version
        ));
    }
    let remote_plugin_id = metadata.remote_plugin_id.trim();
    if remote_plugin_id.is_empty() {
        return Err(
            "invalid remote plugin install metadata: remote plugin id must not be blank"
                .to_string(),
        );
    }
    Ok(remote_plugin_id.to_string())
}

pub const MAX_REMOTE_INSTALL_METADATA_BYTES: u64 = 16 * 1024;
pub const MAX_REMOTE_PLUGIN_ID_BYTES: usize = 1024;

pub fn read_remote_plugin_id(path: &Path) -> io::Result<Option<String>> {
    // Nonblocking open and handle validation reject FIFOs and other non-regular files.
    let file = match open_regular_file(path, RegularFileMode::ReadNoFollow) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut contents = Vec::new();
    file.take(MAX_REMOTE_INSTALL_METADATA_BYTES + 1)
        .read_to_end(&mut contents)?;
    if contents.len() as u64 > MAX_REMOTE_INSTALL_METADATA_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "remote installation metadata exceeds its byte limit",
        ));
    }
    let contents = std::str::from_utf8(&contents)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let id = parse_remote_plugin_id(contents)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    if id.len() > MAX_REMOTE_PLUGIN_ID_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "remote plugin ID exceeds its byte limit",
        ));
    }
    Ok(Some(id))
}
