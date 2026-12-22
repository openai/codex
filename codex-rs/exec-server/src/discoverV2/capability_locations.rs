//! Prewarms installed cache packages and fixed standalone skill locations before discovery.

mod candidates;
use candidates::CandidateCapabilityLocations;

use std::collections::BTreeMap;
use std::io;

use crate::LocalFileSystem;
use codex_file_system::ExecutorFileSystem;
use codex_file_system::WalkEntryKind;
use codex_file_system::WalkOptions;
use codex_file_watcher::WatchPath;
use codex_utils_path_uri::PathUri;
use serde::Deserialize;
use serde::Serialize;

use codex_core_plugin_common::installed::PLUGINS_CACHE_DIR;
use codex_core_plugin_common::installed::REMOTE_PLUGIN_INSTALL_METADATA_FILE;
use codex_core_plugin_common::installed::active_plugin_version;
use codex_core_plugin_common::installed::read_remote_plugin_id;
use codex_core_plugin_common::plugin_id::PluginId;

/// Fixed paths are supplied by the executor, not read from the sandbox helper's sanitized env.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CapabilityLocationRequest {
    pub codex_home: PathUri,
    pub user_home: Option<PathUri>,
    pub system_skills_root: Option<PathUri>,
}

const MAX_LOCATIONS: usize = 512;
const AGENTS_SKILLS_SUFFIX: &str = ".agents/skills";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CapabilityLocation {
    pub root: PathUri,
    pub standalone_root_id: Option<String>,
    pub plugin: Option<InstalledPlugin>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct InstalledPlugin {
    pub id: String,
    pub version: String,
    pub remote_plugin_id: Option<String>,
}

/// Selected locations; membership does not authorize capability reads.
#[derive(Clone, Default)]
pub(crate) struct CapabilityLocations {
    pub locations: Vec<CapabilityLocation>,
    pub watches: Vec<WatchPath>,
    pub warnings: Vec<String>,
}

impl CapabilityLocations {
    pub(super) async fn plugin_receipts_match(&self) -> io::Result<bool> {
        let mut receipts = Vec::new();
        for location in &self.locations {
            let Some(plugin) = &location.plugin else {
                continue;
            };
            let Some(package) = location.root.to_abs_path()?.parent() else {
                return Ok(false);
            };
            receipts.push((
                package.join(REMOTE_PLUGIN_INSTALL_METADATA_FILE),
                plugin.remote_plugin_id.clone(),
            ));
        }
        if receipts.is_empty() {
            return Ok(true);
        }
        tokio::task::spawn_blocking(move || {
            receipts.into_iter().all(|(path, expected)| {
                read_remote_plugin_id(path.as_path()).is_ok_and(|current| current == expected)
            })
        })
        .await
        .map_err(io::Error::other)
    }
}

/// Resolves fixed home/cache roots on the executor without reading configuration or using a cwd.
pub(crate) async fn prewarm_locations(
    fs: &LocalFileSystem,
    request: &CapabilityLocationRequest,
) -> io::Result<CapabilityLocations> {
    let codex_home = request.codex_home.to_abs_path()?;
    let user_home = request
        .user_home
        .as_ref()
        .map(PathUri::to_abs_path)
        .transpose()?;
    // Fixed standalone roots extend Flora's V1 root; project skill discovery is deferred.
    let mut skill_roots = vec![("codex-home-skills", codex_home.join("skills"))];
    if let Some(home) = user_home {
        skill_roots.push(("user-agent-skills", home.join(AGENTS_SKILLS_SUFFIX)));
    }
    if let Some(system_root) = &request.system_skills_root {
        skill_roots.push(("system-skills", system_root.to_abs_path()?));
    }
    CandidateCapabilityLocations::resolve(
        fs,
        Some(PathUri::from_abs_path(&codex_home.join(PLUGINS_CACHE_DIR))),
        skill_roots
            .into_iter()
            .map(|(id, root)| crate::SkillDiscoveryRoot {
                id: id.to_string(),
                path: PathUri::from_abs_path(&root),
            })
            .collect(),
    )
    .await
}

async fn discover_cached_plugins(
    fs: &LocalFileSystem,
    cache: &PathUri,
) -> io::Result<CapabilityLocations> {
    let mut locations = CapabilityLocations::default();
    // Enumerate packages; the shared selector scans their version directories.
    let walk = match fs
        .walk(
            cache,
            WalkOptions {
                max_depth: 1,
                max_directories: 2_000,
                max_entries: 20_000,
                follow_directory_symlinks: true,
                // Hidden aliases must not shadow real marketplaces.
                prune_hidden_directories: true,
            },
            /*sandbox*/ None,
        )
        .await
    {
        Ok(walk) => walk,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(locations),
        Err(error) => return Err(error),
    };
    // Reported walk errors must not become a cached partial inventory.
    if let Some(error) = walk.errors.into_iter().next() {
        return Err(io::Error::other(format!(
            "failed to scan plugin cache path {}: {}",
            error.path, error.message
        )));
    }
    if walk.truncated {
        locations
            .warnings
            .push("plugin cache traversal limit reached".to_string());
    }
    let mut packages = BTreeMap::new();
    for entry in walk.entries {
        if entry.kind != WalkEntryKind::Directory {
            continue;
        }
        let Some(relative) = entry.path.relative_path_from(cache) else {
            continue;
        };
        let parts = relative.split(['/', '\\']).collect::<Vec<_>>();
        let [marketplace, name] = parts.as_slice() else {
            continue;
        };
        let Ok(id) = PluginId::new((*name).to_string(), (*marketplace).to_string()) else {
            continue;
        };
        packages.insert(id.as_key(), entry.path.to_abs_path()?);
    }
    tokio::task::spawn_blocking(move || {
        let installed = packages.into_iter().filter_map(|(id, package_root)| {
            let version = active_plugin_version(&package_root)?;
            Some((id, package_root, version))
        });
        for (index, (id, package_root, version)) in installed.enumerate() {
            // Bound receipt reads even when some plugins have unreadable metadata.
            if index == MAX_LOCATIONS {
                locations.warnings.push(format!(
                    "plugin cache reached its {MAX_LOCATIONS}-location limit"
                ));
                break;
            }
            let metadata_path = package_root.join(REMOTE_PLUGIN_INSTALL_METADATA_FILE);
            let remote_plugin_id = match read_remote_plugin_id(metadata_path.as_path()) {
                Ok(remote_plugin_id) => remote_plugin_id,
                Err(error) => {
                    if crate::regular_file::is_file_lock_error(&error)
                        && let Some(metrics) = codex_otel::global()
                    {
                        let _ = metrics.counter_with_description(
                            "exec_server_discovery_plugin_receipt_locked_total",
                            "Number of times discovery skipped a plugin because its receipt was locked.",
                            /*inc*/ 1,
                            &[],
                        );
                    }
                    locations.warnings.push(format!(
                        "could not read remote installation metadata for {id}: {error}"
                    ));
                    // Unknown ownership must not fall back to local enablement.
                    continue;
                }
            };
            locations.locations.push(CapabilityLocation {
                root: PathUri::from_abs_path(&package_root.join(&version)),
                standalone_root_id: None,
                plugin: Some(InstalledPlugin {
                    id,
                    version,
                    remote_plugin_id,
                }),
            });
        }
        locations
    })
    .await
    .map_err(io::Error::other)
}

#[cfg(test)]
#[path = "tests/capability_locations_tests.rs"]
pub(crate) mod tests;
