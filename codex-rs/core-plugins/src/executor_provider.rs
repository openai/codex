//! Resolves selected plugin roots through their owning executor's filesystem.
//! Resource locations retain that environment's authority.

use crate::PluginProvider;
use crate::manifest::parse_plugin_manifest_uri;
use codex_exec_server::CapabilityRootDiscovery;
use codex_exec_server::EnvironmentAccess;
use codex_exec_server::EnvironmentAccessKey;
use codex_exec_server::EnvironmentManager;
use codex_exec_server::ExecutorFileSystem;
use codex_exec_server::FileSystemEnvironmentAccessor;
use codex_exec_server::FileSystemSandboxContext;
use codex_exec_server::GetMetadataOptions;
use codex_exec_server::ReadFileOptions;
use codex_exec_server::SelectedRootFileSystemLookup;
use codex_plugin::ResolvedPlugin;
use codex_plugin::ResolvedPluginError;
use codex_protocol::capabilities::CapabilityRootLocation;
use codex_protocol::capabilities::SelectedCapabilityRoot;
use codex_utils_path_uri::PathUri;
use codex_utils_path_uri::PathUriParseError;
use codex_utils_plugins::DISCOVERABLE_PLUGIN_MANIFEST_PATHS;
use futures::StreamExt;
use futures::TryStreamExt;
use std::fmt;
use std::io;
use std::sync::Arc;
use thiserror::Error;

const MAX_CONCURRENT_MANIFEST_PROBES: usize = 256;

/// Failure to resolve an environment-owned capability root as a plugin package.
#[derive(Debug, Error)]
pub enum ExecutorPluginProviderError {
    #[error("discovery failed for selected capability root `{root_id}`")]
    DiscoveryFailed { root_id: String },
    #[error(
        "selected capability root `{root_id}` references unavailable environment `{environment_id}`"
    )]
    UnavailableEnvironment {
        root_id: String,
        environment_id: String,
    },
    #[error("failed to inspect selected capability root `{root_id}` at {path}: {source}")]
    InspectRoot {
        root_id: String,
        path: PathUri,
        #[source]
        source: io::Error,
    },
    #[error("selected capability root `{root_id}` path {path} is not a directory")]
    RootNotDirectory { root_id: String, path: PathUri },
    #[error(
        "failed to resolve plugin manifest path `{relative_path}` below selected capability root `{root_id}` at {root}: {source}"
    )]
    InvalidManifestPath {
        root_id: String,
        root: PathUri,
        relative_path: &'static str,
        #[source]
        source: PathUriParseError,
    },
    #[error("failed to inspect plugin manifest for `{root_id}` at {path}: {source}")]
    InspectManifest {
        root_id: String,
        path: PathUri,
        #[source]
        source: io::Error,
    },
    #[error("failed to read plugin manifest for `{root_id}` at {path}: {source}")]
    ReadManifest {
        root_id: String,
        path: PathUri,
        #[source]
        source: io::Error,
    },
    #[error("failed to parse plugin manifest for `{root_id}` at {path}: {source}")]
    ParseManifest {
        root_id: String,
        path: PathUri,
        #[source]
        source: serde_json::Error,
    },
    #[error("failed to construct plugin descriptor for `{root_id}`: {source}")]
    ConstructDescriptor {
        root_id: String,
        #[source]
        source: ResolvedPluginError,
    },
}

/// Resolves plugin packages through the filesystem owned by an execution environment.
#[derive(Clone)]
pub struct ExecutorPluginProvider<'a>(FileSystems<'a>);

#[derive(Clone)]
enum FileSystems<'a> {
    Registry(Arc<EnvironmentManager>),
    Selected(SelectedRootFileSystemLookup<'a>),
    Bound(&'a SelectedCapabilityRoot, Arc<dyn ExecutorFileSystem>),
}

impl fmt::Debug for ExecutorPluginProvider<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExecutorPluginProvider")
            .finish_non_exhaustive()
    }
}

/// Ownership of a selected root, independently of whether its manifest can be parsed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PluginRootOwnership {
    Plugin,
    Standalone,
}

/// A resolved plugin paired with the concrete filesystem used to read it.
#[derive(Clone)]
pub struct ResolvedExecutorPlugin {
    plugin: ResolvedPlugin,
    file_system: Arc<dyn ExecutorFileSystem>,
}

impl ResolvedExecutorPlugin {
    /// Returns the source-neutral plugin descriptor.
    pub fn plugin(&self) -> &ResolvedPlugin {
        &self.plugin
    }

    /// Returns the concrete filesystem that resolved the descriptor.
    pub fn file_system(&self) -> &dyn ExecutorFileSystem {
        self.file_system.as_ref()
    }
}

impl<'a> ExecutorPluginProvider<'a> {
    /// Creates a provider backed by the active execution environments.
    pub fn new(environment_manager: Arc<EnvironmentManager>) -> Self {
        Self(FileSystems::Registry(environment_manager))
    }

    /// Resolves packages only on the filesystems selected for this step.
    pub fn for_selected_roots(lookup: SelectedRootFileSystemLookup<'a>) -> Self {
        Self(FileSystems::Selected(lookup))
    }

    /// Captures one root's filesystem so reads use the same executor as their cache key.
    pub fn bind_root<'r>(
        &self,
        root: &'r SelectedCapabilityRoot,
    ) -> Result<(ExecutorPluginProvider<'r>, EnvironmentAccessKey), ExecutorPluginProviderError>
    {
        let fs = self.file_system(root).inspect_err(|err| {
            tracing::warn!(%err, "selected plugin filesystem unavailable");
        })?;
        let key = FileSystemEnvironmentAccessor::unrestricted(&fs).cache_key();
        Ok((ExecutorPluginProvider(FileSystems::Bound(root, fs)), key))
    }

    fn file_system(
        &self,
        root: &SelectedCapabilityRoot,
    ) -> Result<Arc<dyn ExecutorFileSystem>, ExecutorPluginProviderError> {
        let CapabilityRootLocation::Environment { environment_id, .. } = &root.location;
        match &self.0 {
            FileSystems::Selected(lookup) => lookup(root),
            FileSystems::Bound(selected, fs) => (*selected == root).then(|| Arc::clone(fs)),
            FileSystems::Registry(manager) => manager
                .get_environment(environment_id)
                .map(|env| env.get_filesystem()),
        }
        .ok_or_else(|| ExecutorPluginProviderError::UnavailableEnvironment {
            root_id: root.id.clone(),
            environment_id: environment_id.clone(),
        })
    }

    /// Classifies ownership before capability parsing. Failed discovery or metadata
    /// access returns an error, not evidence that a root is standalone.
    pub async fn root_ownership(
        &self,
        selected_root: &SelectedCapabilityRoot,
        discovery: Option<&CapabilityRootDiscovery>,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> Result<PluginRootOwnership, ExecutorPluginProviderError> {
        let CapabilityRootLocation::Environment { path, .. } = &selected_root.location;
        if let Some(discovery) = discovery {
            if discovery.error.is_some() {
                return Err(ExecutorPluginProviderError::DiscoveryFailed {
                    root_id: selected_root.id.clone(),
                });
            }
            if discovery.plugin.is_some()
                || discovery.namespace_manifests.iter().any(|manifest| {
                    manifest
                        .path
                        .parent()
                        .and_then(|directory| directory.parent())
                        .is_some_and(|plugin_root| path.starts_with(&plugin_root))
                })
            {
                return Ok(PluginRootOwnership::Plugin);
            }
        }
        let file_system = self.file_system(selected_root)?;
        // Warning-free discovery can still omit hidden ancestor manifests.
        let manifest = find_manifest(
            selected_root,
            std::iter::successors(Some(path.clone()), PathUri::parent),
            file_system.as_ref(),
            GetMetadataOptions {
                follow_symlinks: false,
            },
            sandbox,
        )
        .await?;
        Ok(if manifest.is_some() {
            PluginRootOwnership::Plugin
        } else {
            PluginRootOwnership::Standalone
        })
    }

    /// Resolves a plugin and retains the exact filesystem used for package access.
    #[tracing::instrument(name = "plugins.executor.package.resolve", skip_all)]
    pub async fn resolve_bound(
        &self,
        selected_root: &SelectedCapabilityRoot,
    ) -> Result<Option<ResolvedExecutorPlugin>, ExecutorPluginProviderError> {
        let plugin_root = selected_plugin_root(selected_root);
        let file_system = self.file_system(selected_root)?;
        let plugin = resolve_plugin_root(selected_root, plugin_root, file_system.as_ref()).await?;

        Ok(plugin.map(|plugin| ResolvedExecutorPlugin {
            plugin,
            file_system,
        }))
    }
}

impl PluginProvider for ExecutorPluginProvider<'_> {}

fn selected_plugin_root(selected_root: &SelectedCapabilityRoot) -> PathUri {
    let CapabilityRootLocation::Environment { path, .. } = &selected_root.location;
    path.clone()
}

async fn resolve_plugin_root(
    selected_root: &SelectedCapabilityRoot,
    plugin_root: PathUri,
    file_system: &dyn ExecutorFileSystem,
) -> Result<Option<ResolvedPlugin>, ExecutorPluginProviderError> {
    let root_id = &selected_root.id;
    let CapabilityRootLocation::Environment { environment_id, .. } = &selected_root.location;
    let root_metadata = file_system
        .get_metadata(
            &plugin_root,
            GetMetadataOptions::default(),
            /*sandbox*/ None,
        )
        .await
        .map_err(|source| ExecutorPluginProviderError::InspectRoot {
            root_id: root_id.clone(),
            path: plugin_root.clone(),
            source,
        })?;
    if !root_metadata.is_directory {
        return Err(ExecutorPluginProviderError::RootNotDirectory {
            root_id: root_id.clone(),
            path: plugin_root,
        });
    }

    let Some(manifest_uri) = find_manifest(
        selected_root,
        std::iter::once(plugin_root.clone()),
        file_system,
        GetMetadataOptions::default(),
        /*sandbox*/ None,
    )
    .await?
    else {
        return Ok(None);
    };
    let contents = file_system
        .read_file_text(
            &manifest_uri,
            ReadFileOptions::default(),
            /*sandbox*/ None,
        )
        .await
        .map_err(|source| ExecutorPluginProviderError::ReadManifest {
            root_id: root_id.clone(),
            path: manifest_uri.clone(),
            source,
        })?;
    let manifest =
        parse_plugin_manifest_uri(&plugin_root, &manifest_uri, &contents).map_err(|source| {
            ExecutorPluginProviderError::ParseManifest {
                root_id: root_id.clone(),
                path: manifest_uri.clone(),
                source,
            }
        })?;

    let plugin = ResolvedPlugin::from_environment(
        root_id.clone(),
        environment_id.clone(),
        plugin_root,
        manifest_uri,
        manifest,
    )
    .map_err(|source| ExecutorPluginProviderError::ConstructDescriptor {
        root_id: root_id.clone(),
        source,
    })?;

    Ok(Some(plugin))
}

async fn find_manifest(
    selected_root: &SelectedCapabilityRoot,
    plugin_roots: impl Iterator<Item = PathUri> + Send,
    file_system: &dyn ExecutorFileSystem,
    metadata_options: GetMetadataOptions,
    sandbox: Option<&FileSystemSandboxContext>,
) -> Result<Option<PathUri>, ExecutorPluginProviderError> {
    let root_id = &selected_root.id;
    let roots = futures::stream::iter(plugin_roots)
        .map(|root| async move {
            // Keep lexical ancestors, but resolve aliases before no-follow marker probes.
            // Native anchors need no resolution; `file:///C:` converts to a drive-relative path.
            if metadata_options.follow_symlinks || root.parent().is_none() {
                Ok(root)
            } else {
                file_system
                    .canonicalize(&root, sandbox)
                    .await
                    .map_err(|source| ExecutorPluginProviderError::InspectRoot {
                        root_id: root_id.clone(),
                        path: root.clone(),
                        source,
                    })
            }
        })
        .buffered(MAX_CONCURRENT_MANIFEST_PROBES);
    let probes = roots
        .map_ok(|root| {
            futures::stream::iter(
                (0..DISCOVERABLE_PLUGIN_MANIFEST_PATHS.len())
                    .map(move |index| Ok((root.clone(), index))),
            )
        })
        .try_flatten();
    // Pipeline remote metadata calls while consuming results in ancestor/manifest priority order.
    let mut results = probes
        .map(|probe| async move {
            let (root, marker_index) = probe?;
            let relative_path = DISCOVERABLE_PLUGIN_MANIFEST_PATHS[marker_index];
            let candidate_uri = root.join(relative_path).map_err(|source| {
                ExecutorPluginProviderError::InvalidManifestPath {
                    root_id: root_id.clone(),
                    root,
                    relative_path,
                    source,
                }
            })?;
            match file_system
                .get_metadata(&candidate_uri, metadata_options, sandbox)
                .await
            {
                Ok(metadata)
                    if metadata.is_file
                        || (!metadata_options.follow_symlinks && metadata.is_symlink) =>
                {
                    return Ok(Some(candidate_uri));
                }
                Ok(_) => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(source) => {
                    return Err(ExecutorPluginProviderError::InspectManifest {
                        root_id: root_id.clone(),
                        path: candidate_uri,
                        source,
                    });
                }
            }
            // A symlinked marker directory can hide its manifest, including in an ancestor.
            if !metadata_options.follow_symlinks
                && let Some(directory) = candidate_uri.parent()
            {
                match file_system
                    .get_metadata(&directory, metadata_options, sandbox)
                    .await
                {
                    Ok(metadata) if metadata.is_symlink => return Ok(Some(candidate_uri)),
                    Ok(_) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(source) => {
                        return Err(ExecutorPluginProviderError::InspectManifest {
                            root_id: root_id.clone(),
                            path: directory,
                            source,
                        });
                    }
                }
            }
            Ok(None)
        })
        .buffered(MAX_CONCURRENT_MANIFEST_PROBES);
    while let Some(result) = results.next().await {
        if let Some(manifest) = result? {
            return Ok(Some(manifest));
        }
    }
    Ok(None)
}

#[cfg(test)]
#[path = "executor_provider_tests.rs"]
mod tests;
