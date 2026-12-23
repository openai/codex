use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use codex_config::SkillConfigRuleSelector;
use codex_exec_server::EnvironmentAccessKey;
use codex_protocol::protocol::Product;
use codex_protocol::protocol::SkillScope;
use codex_skills::LoadedSkillRoot;
use codex_skills::SkillMetadata;
use codex_skills::SkillRootSnapshots;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathUri;
use codex_utils_plugins::PluginSkillRoot;
use codex_utils_plugins::migrated_command_skills_root;
use futures::FutureExt;
use futures::StreamExt;
use tokio::sync::OnceCell;
use tokio::sync::Semaphore;

use super::HostSkillRoot;
use super::MAX_CONCURRENT_ROOT_SCANS;
use super::SKILLS_FILENAME;
use super::canonicalize_for_skill_identity;
use super::host::HostSkillRootSnapshot;
use super::load_host_skill_root;
use crate::SkillLoadOutcome;
use crate::host_service::RequestSkillRootSnapshots;
use crate::host_service::config_skill_root_cache_key;

struct MigratedCommandRoot {
    path: AbsolutePathBuf,
    scanned: bool,
    resolved: OnceCell<PathUri>,
}

struct CommandPrefix<'a> {
    shared: &'a OnceCell<PathUri>,
    fallback: PathUri,
}

impl CommandPrefix<'_> {
    fn get(&self) -> &PathUri {
        self.shared.get().unwrap_or(&self.fallback)
    }
}

pub(crate) async fn load_and_merge_host_skill_roots(
    roots: Vec<HostSkillRoot<'_>>,
    root_scan_slots: &Semaphore,
    restriction_product: Option<Product>,
    plugin_skill_snapshots: Option<&SkillRootSnapshots<PluginSkillRoot>>,
) -> SkillLoadOutcome {
    load_and_merge_host_skill_roots_with_request_snapshots(
        roots,
        root_scan_slots,
        restriction_product,
        plugin_skill_snapshots,
        /*request_root_snapshots*/ None,
        &codex_config::SkillConfigRules::default(),
    )
    .await
}

pub(crate) async fn load_and_merge_host_skill_roots_with_request_snapshots(
    roots: Vec<HostSkillRoot<'_>>,
    root_scan_slots: &Semaphore,
    restriction_product: Option<Product>,
    plugin_skill_snapshots: Option<&SkillRootSnapshots<PluginSkillRoot>>,
    request_root_snapshots: Option<&RequestSkillRootSnapshots>,
    rules: &codex_config::SkillConfigRules,
) -> SkillLoadOutcome {
    let system_index = roots
        .iter()
        .position(|root| root.scope == SkillScope::System);
    let mut migrated_command_roots = HashMap::new();
    for root in &roots {
        if let Some(plugin_root) = root.plugin_root() {
            let commands = migrated_command_roots
                .entry(plugin_root.clone())
                .or_insert_with(|| MigratedCommandRoot {
                    path: migrated_command_skills_root(plugin_root),
                    scanned: false,
                    resolved: OnceCell::new(),
                });
            commands.scanned |= root.path == commands.path;
        }
    }
    let mut loads = Vec::with_capacity(roots.len());
    for (root_index, root) in roots.into_iter().enumerate() {
        let commands = root
            .plugin_root()
            .and_then(|path| migrated_command_roots.get(path));
        loads.push(async move {
            let is_command_root = commands.is_some_and(|commands| root.path == commands.path);
            let nested_command_root = commands.is_some_and(|commands| {
                !is_command_root && root.path.as_path().starts_with(&commands.path)
            });
            let plugin_skill_root = root.plugin_skill_root();
            let file_system = root.file_system;
            let request_snapshot = if plugin_skill_root.is_none() {
                request_root_snapshots.map(|snapshots| {
                    Arc::clone(
                        snapshots
                            .write()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .entry(config_skill_root_cache_key(&root))
                            .or_insert_with(|| Arc::new(OnceCell::new())),
                    )
                })
            } else {
                None
            };
            let load = async {
                let _root_scan_slot = root_scan_slots
                    .acquire()
                    .await
                    .unwrap_or_else(|_| unreachable!());
                let cached_snapshot = plugin_skill_root
                    .as_ref()
                    .and_then(|plugin_skill_root| plugin_skill_snapshots?.get(plugin_skill_root));
                match cached_snapshot {
                    Some(snapshot) => HostSkillRootSnapshot {
                        root: snapshot.root,
                        root_timed_out: false,
                        skills: snapshot.skills,
                        skill_discovery_path_by_path: snapshot.skill_discovery_path_by_path,
                        errors: snapshot.errors,
                        file_system: file_system.cache_key(),
                        is_agent_plugin: snapshot.is_agent_plugin,
                    },
                    None => {
                        let snapshot = load_host_skill_root(root).await;
                        if let Some(plugin_skill_snapshots) = plugin_skill_snapshots
                            && let Some(plugin_skill_root) = plugin_skill_root
                        {
                            plugin_skill_snapshots.insert(
                                plugin_skill_root,
                                LoadedSkillRoot {
                                    root: snapshot.root.clone(),
                                    skills: snapshot.skills.clone(),
                                    skill_discovery_path_by_path: Arc::clone(
                                        &snapshot.skill_discovery_path_by_path,
                                    ),
                                    errors: snapshot.errors.clone(),
                                    is_agent_plugin: snapshot.is_agent_plugin,
                                },
                            );
                        }
                        snapshot
                    }
                }
            }
            .boxed();
            let snapshot = if let Some(snapshot) = request_snapshot {
                snapshot.get_or_init(|| load).await.clone()
            } else {
                load.await
            };
            // Use the scan's path for every root of this plugin, including cached scans.
            // Only an alias or nested root without a direct scan needs a separate lookup.
            if let Some(commands) = commands {
                // A failed root scan can carry the unresolved alias, including on cache hits.
                if is_command_root
                    && !snapshot
                        .errors
                        .iter()
                        .any(|error| error.path == commands.path)
                {
                    let _ = commands
                        .resolved
                        .set(PathUri::from_abs_path(&snapshot.root));
                } else if !commands.scanned && !snapshot.skills.is_empty() {
                    commands
                        .resolved
                        .get_or_init(|| async {
                            let root =
                                canonicalize_for_skill_identity(file_system, &commands.path).await;
                            PathUri::from_abs_path(&root)
                        })
                        .await;
                }
            }
            // A separately scanned descendant still knows its canonical prefix if the parent failed.
            let prefix = commands.map(|commands| CommandPrefix {
                shared: &commands.resolved,
                fallback: PathUri::from_abs_path(if nested_command_root {
                    &snapshot.root
                } else {
                    &commands.path
                }),
            });
            (root_index, prefix, snapshot)
        });
    }
    let mut indexed_snapshots = futures::stream::iter(loads)
        .buffer_unordered(MAX_CONCURRENT_ROOT_SCANS)
        .collect::<Vec<_>>()
        .await;
    indexed_snapshots.sort_unstable_by_key(|(root_index, _, _)| *root_index);

    let mut product_filtered_roots = HashSet::new();
    for (_, _, snapshot) in &mut indexed_snapshots {
        let count = snapshot.skills.len();
        snapshot
            .skills
            .retain(|skill| skill.matches_product_restriction_for_product(restriction_product));
        // A load error can hide a product-restricted sibling from the filter above.
        if snapshot.skills.len() != count || !snapshot.errors.is_empty() {
            product_filtered_roots.insert(snapshot.root.clone());
        }
    }

    let mut native_plugin_skill_names = HashMap::<String, HashSet<String>>::new();
    for skill in indexed_snapshots
        .iter()
        .flat_map(|(_, commands, snapshot)| {
            let migrated = commands.as_ref().map(CommandPrefix::get);
            snapshot.skills.iter().filter(move |skill| {
                !migrated.is_some_and(|root| skill.path_to_skills_md.starts_with(root))
            })
        })
    {
        if let Some(plugin_id) = &skill.plugin_id {
            native_plugin_skill_names
                .entry(plugin_id.clone())
                .or_default()
                .insert(skill.name.clone());
        }
    }
    for (_, commands, snapshot) in &mut indexed_snapshots {
        let Some(migrated) = commands.as_ref().map(CommandPrefix::get) else {
            continue;
        };
        snapshot.skills.retain(|skill| {
            !skill.path_to_skills_md.starts_with(migrated)
                || skill.plugin_id.as_ref().is_none_or(|plugin_id| {
                    native_plugin_skill_names
                        .get(plugin_id)
                        .is_none_or(|names| !names.contains(&skill.name))
                })
        });
    }

    let mut outcome = merge_host_skill_root_snapshots(
        indexed_snapshots
            .into_iter()
            .map(|(_, _, snapshot)| snapshot)
            .collect(),
        system_index,
        rules,
    );
    outcome.product_filtered_roots = product_filtered_roots;
    outcome
}

// Match same-named curated plugins by service ID. Never let a replacement
// broaden invocation permissions or bypass a disabled system skill.
fn dedup_bundled_skills(
    skills: &mut Vec<SkillMetadata>,
    system_root: Option<&AbsolutePathBuf>,
    system_root_timed_out: bool,
    rules: &codex_config::SkillConfigRules,
) {
    const REPLACEMENTS: &[(&str, &str)] =
        &[("review-agent", "plugins_6b0f3db8fa94819183ad2c18318fcd06")];
    for &(name, remote_id) in REPLACEMENTS {
        let bundled = |s: &SkillMetadata| s.scope == SkillScope::System && s.name == name;
        let fallback = skills.iter().find(|s| bundled(s));
        // A timed-out bundled skill still owns its name and path opt-outs.
        let relative_path = Path::new(name).join(SKILLS_FILENAME);
        let bundled_path = match fallback {
            Some(skill) => Some(skill.path_to_skills_md.clone()),
            None => system_root.map(|root| PathUri::from_abs_path(&root.join(&relative_path))),
        };
        let is_disabled =
            |path: &PathUri| rules.resolve_disabled_paths([(name, path)]).contains(path);
        // If the system root timed out, check possible canonical paths with the same rule order.
        let disabled = bundled_path.as_ref().is_some_and(is_disabled)
            || (system_root_timed_out
                && rules.entries.iter().any(|rule| {
                    matches!(&rule.selector, SkillConfigRuleSelector::Path(path)
                        if path.to_path_buf().ends_with(&relative_path) && is_disabled(path))
                }));
        let implicit = fallback.is_some_and(SkillMetadata::allows_implicit_invocation);
        let plugin = format!("{name}@openai-curated-remote");
        let hosted = format!("{name}:{name}");
        let mut selected = false;
        skills.retain(|s| {
            if s.plugin_id.as_deref() != Some(plugin.as_str()) || s.name != hosted {
                return true;
            }
            if selected
                || disabled
                || s.remote_plugin_id.as_deref() != Some(remote_id)
                || (!implicit && s.allows_implicit_invocation())
            {
                return false;
            }
            selected = true;
            true
        });
        if selected {
            skills.retain(|s| !bundled(s));
        }
    }
}

fn merge_host_skill_root_snapshots(
    snapshots: Vec<HostSkillRootSnapshot>,
    system_index: Option<usize>,
    rules: &codex_config::SkillConfigRules,
) -> SkillLoadOutcome {
    let mut skills = Vec::new();
    let mut errors = Vec::new();
    let mut skill_roots = Vec::new();
    let mut skill_root_by_path = HashMap::new();
    let mut skill_discovery_path_by_path = HashMap::new();
    let mut agent_plugin_skill_paths = HashSet::new();
    let mut file_systems_by_skill_path = HashMap::<PathUri, EnvironmentAccessKey>::new();

    let system_root = system_index.and_then(|index| snapshots.get(index));
    let system_root_timed_out = system_root.is_some_and(|snapshot| snapshot.root_timed_out);
    let system_root = system_root.map(|snapshot| snapshot.root.clone());
    for snapshot in snapshots {
        if !snapshot.skills.is_empty() && !skill_roots.contains(&snapshot.root) {
            skill_roots.push(snapshot.root.clone());
        }
        for skill in &snapshot.skills {
            let path = skill.path_to_skills_md.clone();
            if !skill_root_by_path.contains_key(&path) {
                skill_root_by_path.insert(path.clone(), snapshot.root.clone());
                if let Some(discovery_path) = snapshot.skill_discovery_path_by_path.get(&path) {
                    skill_discovery_path_by_path.insert(path.clone(), discovery_path.clone());
                }
                file_systems_by_skill_path.insert(path.clone(), snapshot.file_system.clone());
                if snapshot.is_agent_plugin {
                    agent_plugin_skill_paths.insert(path);
                }
            }
        }
        skills.extend(snapshot.skills);
        errors.extend(snapshot.errors);
    }

    let mut seen_paths = HashSet::new();
    skills.retain(|skill| seen_paths.insert(skill.path_to_skills_md.clone()));
    dedup_bundled_skills(
        &mut skills,
        system_root.as_ref(),
        system_root_timed_out,
        rules,
    );
    let retained_paths = skills
        .iter()
        .map(|skill| skill.path_to_skills_md.clone())
        .collect::<HashSet<_>>();
    skill_root_by_path.retain(|path, _| retained_paths.contains(path));
    skill_discovery_path_by_path.retain(|path, _| retained_paths.contains(path));
    let retained_roots = skill_root_by_path.values().collect::<HashSet<_>>();
    skill_roots.retain(|root| retained_roots.contains(root));
    file_systems_by_skill_path.retain(|path, _| retained_paths.contains(path));
    agent_plugin_skill_paths.retain(|path| retained_paths.contains(path));
    // Keep native path ordering: URI escaping can reorder same-name skills.
    skills.sort_by_cached_key(|skill| {
        (
            scope_rank(skill.scope),
            skill.name.clone(),
            skill.path_to_skills_md.to_abs_path().ok(),
        )
    });

    SkillLoadOutcome::from_parts(
        skills,
        errors,
        skill_roots,
        skill_root_by_path,
        skill_discovery_path_by_path,
        agent_plugin_skill_paths,
        file_systems_by_skill_path,
    )
}

fn scope_rank(scope: SkillScope) -> u8 {
    match scope {
        SkillScope::Repo => 0,
        SkillScope::User => 1,
        SkillScope::System => 2,
        SkillScope::Admin => 3,
    }
}

#[cfg(test)]
#[path = "host_merge_tests.rs"]
mod tests;
