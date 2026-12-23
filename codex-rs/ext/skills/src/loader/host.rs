use std::collections::HashMap;
use std::io;
use std::sync::Arc;

use codex_exec_server::EnvironmentAccess;
use codex_exec_server::EnvironmentAccessKey;
use codex_protocol::protocol::SkillScope;
use codex_skills::ParsedSkillFrontmatter;
use codex_skills::SkillError;
use codex_skills::SkillMetadata;
use codex_skills::parse_skill_frontmatter_metadata;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathUri;
use codex_utils_plugins::PluginIdentity;
use codex_utils_plugins::PluginSkillRoot;
use codex_utils_plugins::SkillDiscoveryMode;
use futures::StreamExt;
use tracing::error;

use super::MAX_QUALIFIED_NAME_LEN;
use super::SKILLS_METADATA_DIR;
use super::SKILLS_METADATA_FILENAME;
use super::discovery::DiscoveredSkill;
use super::discovery::MAX_CONCURRENT_SKILL_LOADS;
use super::discovery::SkillDiscovery;
use super::discovery::SkillDiscoveryLayout;
use super::discovery::SkillMetadataDiscovery;
use super::discovery::discover_skills;
use super::discovery::get_discovery_metadata;
use super::discovery::read_discovery_file;
use super::discovery::with_discovery_timeout;
use super::metadata::LoadedSkillMetadata;
use super::metadata::load_host_skill_metadata;
use super::metadata::sanitize_single_line;
use super::metadata::validate_len;
use super::namespace::SkillNamespaceResolver;

/// A resolved host skill root ready for filesystem discovery.
pub(crate) struct HostSkillRoot<'a> {
    pub(crate) path: AbsolutePathBuf,
    pub(crate) scope: SkillScope,
    pub(crate) file_system: &'a dyn EnvironmentAccess,
    plugin: Option<PluginSkillRootContext>,
}

struct PluginSkillRootContext {
    identity: PluginIdentity,
    namespace: String,
    root: AbsolutePathBuf,
    discovery_mode: SkillDiscoveryMode,
}

impl<'a> HostSkillRoot<'a> {
    pub(crate) fn host(
        path: AbsolutePathBuf,
        scope: SkillScope,
        file_system: &'a dyn EnvironmentAccess,
    ) -> Self {
        Self {
            path,
            scope,
            file_system,
            plugin: None,
        }
    }

    pub(crate) fn plugin(root: PluginSkillRoot, file_system: &'a dyn EnvironmentAccess) -> Self {
        Self {
            path: root.path,
            scope: SkillScope::User,
            file_system,
            plugin: Some(PluginSkillRootContext {
                identity: root.plugin_identity,
                namespace: root.plugin_namespace,
                root: root.plugin_root,
                discovery_mode: root.discovery_mode,
            }),
        }
    }

    /// Returns the owning plugin identity when this root belongs to a plugin.
    pub(crate) fn plugin_identity(&self) -> Option<&PluginIdentity> {
        self.plugin.as_ref().map(|plugin| &plugin.identity)
    }

    pub(crate) fn plugin_namespace(&self) -> Option<&str> {
        self.plugin.as_ref().map(|plugin| plugin.namespace.as_str())
    }

    pub(crate) fn plugin_root(&self) -> Option<&AbsolutePathBuf> {
        self.plugin.as_ref().map(|plugin| &plugin.root)
    }

    pub(crate) fn plugin_skill_root(&self) -> Option<PluginSkillRoot> {
        self.plugin.as_ref().map(|plugin| PluginSkillRoot {
            path: self.path.clone(),
            plugin_identity: plugin.identity.clone(),
            plugin_namespace: plugin.namespace.clone(),
            plugin_root: plugin.root.clone(),
            discovery_mode: plugin.discovery_mode,
        })
    }

    pub(crate) fn discovery_mode(&self) -> SkillDiscoveryMode {
        self.plugin
            .as_ref()
            .map_or(SkillDiscoveryMode::Recursive, |plugin| {
                plugin.discovery_mode
            })
    }
}

/// Skills and errors loaded from one host root.
#[derive(Clone)]
pub(crate) struct HostSkillRootSnapshot {
    pub(crate) root: AbsolutePathBuf,
    pub(super) root_timed_out: bool,
    pub(crate) skills: Vec<SkillMetadata>,
    pub(crate) skill_discovery_path_by_path: Arc<HashMap<PathUri, PathUri>>,
    pub(crate) errors: Vec<SkillError>,
    pub(crate) file_system: EnvironmentAccessKey,
    pub(crate) is_agent_plugin: bool,
}

struct ResolvedDiscoveredSkill {
    skill: DiscoveredSkill,
    path: AbsolutePathBuf,
    path_uri: PathUri,
}

pub(crate) async fn load_host_skill_root(root: HostSkillRoot<'_>) -> HostSkillRootSnapshot {
    let is_agent_plugin = root.discovery_mode() == SkillDiscoveryMode::DirectChildren;
    let canonical_root = canonicalize_skill_root(root.file_system, &root.path).await;
    let (skills, skill_discovery_path_by_path, errors) = match &canonical_root {
        Ok(path) => load_skills_under_root(&root, path).await,
        Err(error) => (Vec::new(), Arc::default(), vec![error.clone()]),
    };
    HostSkillRootSnapshot {
        root_timed_out: canonical_root.is_err(),
        root: canonical_root.unwrap_or(root.path),
        skills,
        skill_discovery_path_by_path,
        errors,
        file_system: root.file_system.cache_key(),
        is_agent_plugin,
    }
}

async fn load_skills_under_root(
    skill_root: &HostSkillRoot<'_>,
    root: &AbsolutePathBuf,
) -> (
    Vec<SkillMetadata>,
    Arc<HashMap<PathUri, PathUri>>,
    Vec<SkillError>,
) {
    let file_system = skill_root.file_system;
    let plugin_identity = skill_root.plugin_identity();
    let plugin_root = match skill_root.plugin_root() {
        Some(plugin_root) => match canonicalize_skill_root(file_system, plugin_root).await {
            Ok(path) => Some(path),
            Err(error) => return (Vec::new(), Arc::default(), vec![error]),
        },
        None => None,
    };
    let discovery_mode = skill_root.discovery_mode();
    let layout = match (skill_root.scope, discovery_mode) {
        (SkillScope::System, _) => SkillDiscoveryLayout::System,
        (_, SkillDiscoveryMode::DirectChildren) => SkillDiscoveryLayout::AgentPlugin,
        (_, SkillDiscoveryMode::Recursive) => SkillDiscoveryLayout::Host,
    };
    let SkillDiscovery {
        skills,
        plugin_roots,
        mut namespace_roots,
        warnings,
        error,
    } = discover_skills(file_system, &PathUri::from_abs_path(root), layout).await;
    for warning in warnings {
        error!("{warning}");
    }
    if let Some(message) = error {
        return (
            Vec::new(),
            Arc::default(),
            vec![SkillError {
                path: root.clone(),
                message,
            }],
        );
    }
    let resolved_plugin_root = plugin_root.as_ref();
    let mut resolutions = futures::stream::iter(skills)
        .map(|skill| async move {
            let path_uri = match with_discovery_timeout(file_system.canonicalize(&skill.path)).await
            {
                Ok(path) => path,
                // Falling back to a symlink path on timeout can bypass a path-based opt-out.
                Err(error) if error.kind() == io::ErrorKind::TimedOut => {
                    error!("failed to resolve skill path {}: {error}", skill.path);
                    return Some(Err(SkillError {
                        path: skill.path.to_abs_path().unwrap_or_else(|_| root.clone()),
                        message: "timed out resolving skill path".to_string(),
                    }));
                }
                Err(error) if discovery_mode == SkillDiscoveryMode::DirectChildren => {
                    error!("failed to resolve skill path {}: {error}", skill.path);
                    return None;
                }
                Err(_) => skill.path.clone(),
            };
            let path = match path_uri.to_abs_path() {
                Ok(path) => path,
                Err(error) => {
                    error!("failed to convert discovered skill path {path_uri}: {error}");
                    return None;
                }
            };
            if discovery_mode == SkillDiscoveryMode::DirectChildren {
                let Some(plugin_root) = resolved_plugin_root else {
                    error!("Agent Plugin skill root is missing its plugin root");
                    return None;
                };
                if !path.as_path().starts_with(plugin_root.as_path()) {
                    error!(
                        "Agent Plugin skill path {} resolves outside plugin root {}",
                        path.display(),
                        plugin_root.display()
                    );
                    return None;
                }
                match get_discovery_metadata(file_system, &path_uri).await {
                    Ok(metadata) if metadata.is_file => {}
                    Ok(_) => {
                        error!(
                            "Agent Plugin skill path {} is not a regular file",
                            path.display()
                        );
                        return None;
                    }
                    Err(error) => {
                        error!(
                            "failed to inspect Agent Plugin skill path {}: {error}",
                            path.display()
                        );
                        if error.kind() == io::ErrorKind::TimedOut {
                            return Some(Err(SkillError {
                                path,
                                message: "timed out inspecting Agent Plugin skill".to_string(),
                            }));
                        }
                        return None;
                    }
                }
            }
            Some(Ok(ResolvedDiscoveredSkill {
                skill,
                path,
                path_uri,
            }))
        })
        .buffered(MAX_CONCURRENT_SKILL_LOADS)
        .filter_map(futures::future::ready);
    let mut resolved_skills = Vec::new();
    let mut errors = Vec::new();
    while let Some(result) = resolutions.next().await {
        match result {
            Ok(skill) => resolved_skills.push(skill),
            Err(error) => errors.push(error),
        }
    }
    if resolved_skills.is_empty() {
        return (Vec::new(), Arc::default(), errors);
    }

    let root_uri = PathUri::from_abs_path(root);
    namespace_roots.extend(resolved_skills.iter().filter_map(|skill| {
        (skill.path_uri != skill.skill.path)
            .then(|| skill.path_uri.parent())
            .flatten()
    }));
    let skill_paths = resolved_skills
        .iter()
        .map(|skill| skill.path_uri.clone())
        .collect::<Vec<_>>();
    let namespace_resolver = async {
        match skill_root.plugin_namespace() {
            Some(namespace) => SkillNamespaceResolver::with_provided_namespace(namespace),
            None => {
                SkillNamespaceResolver::discover(
                    file_system,
                    &root_uri,
                    &skill_paths,
                    plugin_roots,
                    namespace_roots,
                )
                .await
            }
        }
    };
    let skill_results = futures::stream::iter(resolved_skills)
        .map(|skill| {
            let plugin_root = plugin_root.as_ref();
            async move {
                let discovery_path = skill
                    .skill
                    .path
                    .to_abs_path()
                    .unwrap_or_else(|_| skill.path.clone());
                let result = parse_skill_file(
                    file_system,
                    &skill.skill,
                    &skill.path,
                    &skill.path_uri,
                    skill_root.scope,
                    plugin_identity,
                    plugin_root,
                )
                .await;
                (skill.path, skill.path_uri, discovery_path, result)
            }
        })
        .buffered(MAX_CONCURRENT_SKILL_LOADS)
        .collect::<Vec<_>>();
    let (namespace_resolver, skill_results) = tokio::join!(namespace_resolver, skill_results);

    let mut loaded_skills = Vec::new();
    let mut skill_discovery_path_by_path = HashMap::new();
    for (path, path_uri, discovery_path, result) in skill_results {
        let result = result.and_then(|mut skill| {
            skill.name = namespace_resolver
                .for_skill(&root_uri, &path_uri)
                .qualify(&skill.name)?;
            validate_len(&skill.name, MAX_QUALIFIED_NAME_LEN, "qualified name")
                .map_err(|error| error.to_string())?;
            Ok(skill)
        });
        match result {
            Ok(skill) => {
                skill_discovery_path_by_path.insert(
                    skill.path_to_skills_md.clone(),
                    PathUri::from_abs_path(&discovery_path),
                );
                loaded_skills.push(skill);
            }
            Err(message) if skill_root.scope != SkillScope::System => {
                errors.push(SkillError { path, message });
            }
            Err(_) => {}
        }
    }
    (
        loaded_skills,
        Arc::new(skill_discovery_path_by_path),
        errors,
    )
}

async fn parse_skill_file(
    file_system: &dyn EnvironmentAccess,
    skill: &DiscoveredSkill,
    path: &AbsolutePathBuf,
    path_uri: &PathUri,
    scope: SkillScope,
    plugin_identity: Option<&PluginIdentity>,
    plugin_root: Option<&AbsolutePathBuf>,
) -> Result<SkillMetadata, String> {
    let metadata_path = path_uri
        .parent()
        .and_then(|parent| parent.join(SKILLS_METADATA_DIR).ok())
        .and_then(|directory| directory.join(SKILLS_METADATA_FILENAME).ok());
    let metadata = match &skill.metadata {
        SkillMetadataDiscovery::Present(_) => metadata_path.map(SkillMetadataDiscovery::Present),
        SkillMetadataDiscovery::Probe(_) => metadata_path.map(SkillMetadataDiscovery::Probe),
        SkillMetadataDiscovery::Absent => None,
    }
    .unwrap_or(SkillMetadataDiscovery::Absent);
    let (contents, loaded_metadata) = tokio::join!(
        read_discovery_file(file_system, path_uri),
        load_host_skill_metadata(file_system, path, &metadata, plugin_root),
    );
    let contents = contents.map_err(|error| format!("failed to read file: {error}"))?;
    let ParsedSkillFrontmatter {
        name,
        description,
        short_description,
    } = parse_skill_frontmatter_metadata(&contents, || default_skill_name(path))
        .map_err(|error| error.to_string())?;
    let LoadedSkillMetadata {
        interface,
        dependencies,
        policy,
    } = loaded_metadata?;

    Ok(SkillMetadata {
        name,
        description,
        short_description,
        interface,
        dependencies,
        policy,
        path_to_skills_md: path_uri.clone(),
        scope,
        plugin_id: plugin_identity.map(|identity| identity.plugin_id.clone()),
        remote_plugin_id: plugin_identity.and_then(|identity| identity.remote_plugin_id.clone()),
    })
}

fn default_skill_name(path: &AbsolutePathBuf) -> String {
    path.parent()
        .and_then(|parent| {
            parent
                .file_name()
                .and_then(|name| name.to_str())
                .map(sanitize_single_line)
        })
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "skill".to_string())
}

async fn canonicalize_skill_root(
    file_system: &dyn EnvironmentAccess,
    path: &AbsolutePathBuf,
) -> Result<AbsolutePathBuf, SkillError> {
    let path_uri = PathUri::from_abs_path(path);
    match with_discovery_timeout(file_system.canonicalize(&path_uri))
        .await
        .and_then(|path| path.to_abs_path())
    {
        Ok(canonical) => Ok(canonical),
        Err(error) if error.kind() == io::ErrorKind::TimedOut => {
            error!("timed out resolving skill path {path_uri}");
            Err(SkillError {
                path: path.clone(),
                message: "timed out resolving skill root".to_string(),
            })
        }
        Err(_) => Ok(path.clone()),
    }
}

pub(crate) async fn canonicalize_for_skill_identity(
    file_system: &dyn EnvironmentAccess,
    path: &AbsolutePathBuf,
) -> AbsolutePathBuf {
    canonicalize_skill_root(file_system, path)
        .await
        .unwrap_or_else(|error| error.path)
}

#[cfg(test)]
#[path = "host_tests.rs"]
mod tests;

#[cfg(all(test, unix))]
#[path = "host_io_tests.rs"]
mod io_tests;
