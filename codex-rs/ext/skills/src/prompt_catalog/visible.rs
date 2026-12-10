//! Groups authorized, model-visible skills before any prompt formatting or budgeting.
//! Borrow the prepared entries so their canonical package and alternate read routes stay intact.

use crate::catalog::SkillCatalogEntry;
use codex_extension_api::PluginIdentity;
use codex_utils_plugins::PluginIndex;
use codex_utils_plugins::PluginPriority;
use std::collections::BTreeMap;
use std::collections::HashSet;

pub(super) struct VisibleSkillCatalog<'a> {
    pub plugins: Vec<PluginInfo<'a>>,
    pub standalone_skills: Vec<&'a SkillCatalogEntry>,
}

pub(super) struct PluginInfo<'a> {
    pub identity: PluginIdentity,
    pub name: &'a str,
    pub description: Option<&'a str>,
    pub installed_by_default: bool,
    /// A child can have multiple authorized locations across providers.
    pub skills: BTreeMap<&'a str, Vec<&'a SkillCatalogEntry>>,
}

impl<'a> VisibleSkillCatalog<'a> {
    pub fn new(
        index: &'a PluginIndex,
        skills: impl Iterator<Item = &'a SkillCatalogEntry> + Clone,
    ) -> Self {
        let visible = skills.filter(|skill| skill.is_model_visible());
        // Only infer a remote identity if the loaded plugin and every visible installation agree.
        let mut remote_ids = BTreeMap::new();
        let mut metadata = BTreeMap::new();
        for (local, plugin) in &index.plugins {
            let remote = plugin.remote_id.as_deref();
            metadata.insert((remote.is_some(), remote.unwrap_or(local)), plugin);
            if let Some(remote) = remote {
                remote_ids.insert(local.as_str(), Some(remote));
            }
        }
        for skill in visible.clone() {
            if let (Some(local), Some(remote)) = (
                skill.plugin_id.as_deref(),
                skill.remote_plugin_id.as_deref(),
            ) {
                let agreed = remote_ids.entry(local).or_insert(Some(remote));
                if *agreed != Some(remote) {
                    *agreed = None;
                }
            }
        }

        let mut standalone_skills = Vec::new();
        let mut standalone_ids = HashSet::new();
        let mut groups = BTreeMap::new();
        for skill in visible {
            let local = skill.plugin_id.as_deref();
            let remote = skill
                .remote_plugin_id
                .as_deref()
                .or_else(|| remote_ids.get(local?).copied().flatten());
            let Some(id) = remote.or(local) else {
                if standalone_ids.insert((
                    &skill.authority,
                    &skill.id,
                    skill.main_prompt.environment_id(),
                )) {
                    standalone_skills.push(skill);
                }
                continue;
            };
            let name = skill.name.split_once(':').map_or_else(
                || id.split_once('@').map_or(id, |(name, _)| name),
                |(namespace, _)| namespace,
            );
            let key = (remote.is_some(), id);
            let plugin = groups.entry(key).or_insert_with(|| {
                let metadata = metadata.get(&key);
                PluginInfo {
                    identity: match remote {
                        Some(remote) => PluginIdentity::Remote {
                            remote_plugin_id: remote.to_owned(),
                        },
                        None => PluginIdentity::Local {
                            plugin_id: id.to_owned(),
                        },
                    },
                    name,
                    description: metadata.and_then(|plugin| plugin.description.as_deref()),
                    installed_by_default: metadata
                        .is_some_and(|plugin| plugin.priority != PluginPriority::User),
                    skills: BTreeMap::new(),
                }
            });
            plugin.installed_by_default |= skill.plugin_installed_by_default
                || local
                    .is_some_and(|id| PluginPriority::for_local_id(id) == PluginPriority::Bundled);
            plugin.description = plugin.description.or(skill.plugin_description.as_deref());
            plugin.skills.entry(&skill.name).or_default().push(skill);
        }
        for plugin in groups.values_mut() {
            // Keep qualified names when dropping a namespace would merge distinct skills.
            let short = |name: &'a str| name.split_once(':').map_or(name, |(_, child)| child);
            let mut counts = BTreeMap::new();
            for &name in plugin.skills.keys() {
                *counts.entry(short(name)).or_insert(0) += 1;
            }
            for (name, locations) in std::mem::take(&mut plugin.skills) {
                let suffix = short(name);
                let display = if counts[suffix] == 1 && !suffix.contains(':') {
                    suffix
                } else {
                    name
                };
                plugin.skills.insert(display, locations);
            }
        }
        Self {
            plugins: groups.into_values().collect(),
            standalone_skills,
        }
    }
}
