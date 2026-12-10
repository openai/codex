//! Projects policy-checked skills into the entries shown in a grouped skills catalog.

#[cfg(test)]
mod entries_tests;
mod visible;
use visible::VisibleSkillCatalog;

use codex_utils_plugins::PluginIndex;
use std::collections::BTreeMap;
use std::collections::BTreeSet;

use crate::aliases::AliasPlan;
use crate::catalog::SkillCatalogEntry;
use crate::catalog::SkillSourceKind;
use crate::render::build_alias_plan;
use crate::step_state::SkillsStepState;
use codex_utils_string::approx_token_count;

const ENTRY_TOKENS: usize = 100;

#[derive(Default)]
pub(crate) struct CatalogAccess {
    grants: Option<std::sync::Arc<crate::TurnSkillFilesystemGrants>>,
    repository_environment: Option<String>,
}

impl CatalogAccess {
    fn record(&self, entry: &mut Entry, environment: &str, package: &str) {
        let key = serde_json::json!([environment, package]).to_string();
        let id = blake3::hash(key.as_bytes()).to_hex().to_string();
        let granted = self
            .grants
            .as_ref()
            .is_some_and(|grants| grants.environment_ids.contains(environment));
        entry.access.insert(id, granted);
    }
}

/// A directory is a compact locator only when every known sibling is eligible
/// and belongs to the same plugin. A single child always keeps its file locator.
fn discoverable_directories(host: &[SkillCatalogEntry]) -> BTreeSet<&str> {
    let mut roots = BTreeMap::new();
    for skill in host {
        if let Some(root) = skill.alias_root() {
            let plugin = skill.remote_plugin_id.as_ref().or(skill.plugin_id.as_ref());
            let (owner, count, eligible) = roots.entry(root).or_insert((plugin, 0, true));
            *count += 1;
            *eligible &= !skill.has_filtered_siblings
                && skill.is_model_visible()
                && plugin.is_some()
                && *owner == plugin;
        }
    }
    roots
        .into_iter()
        .filter_map(|(root, (_, count, eligible))| (eligible && count > 1).then_some(root))
        .collect()
}

fn catalog_entries(
    plugins: &PluginIndex,
    step: &SkillsStepState,
    published_roots: &BTreeMap<String, String>,
    access: &CatalogAccess,
) -> Vec<Entry> {
    let all_host = step
        .host_catalog
        .as_ref()
        .map_or(&[][..], |catalog| catalog.entries.as_slice());
    let directories = discoverable_directories(all_host);
    let host = all_host
        .iter()
        .filter(|skill| skill.is_model_visible())
        .collect::<Vec<_>>();
    let mut aliases = build_alias_plan(&host).unwrap_or_default();
    aliases.preserve_host_roots(published_roots);
    let catalog = VisibleSkillCatalog::new(plugins, step.catalog.merged.entries.iter().chain(host));
    let mut entries = Vec::with_capacity(catalog.plugins.len() + catalog.standalone_skills.len());
    for plugin in catalog.plugins {
        let mut entry = Entry {
            id: format!("plugin:{}", plugin.identity.as_str()),
            name: plugin.name.to_owned(),
            description: single_line(plugin.description.unwrap_or_default()),
            prioritized: plugin.installed_by_default,
            ..Default::default()
        };
        for (child, locations) in plugin.skills {
            for location in locations {
                entry.add_location(
                    Some(child),
                    location,
                    &aliases,
                    &directories,
                    access,
                    step.discovery_v2,
                );
            }
        }
        entries.push(entry);
    }
    for primary in catalog.standalone_skills {
        let mut entry = Entry {
            id: serde_json::json!([
                primary.authority.kind,
                primary.authority.id,
                primary.id.0,
                primary.main_prompt.environment_id()
            ])
            .to_string(),
            name: primary.name.clone(),
            description: if step.config.omit_descriptions {
                String::new()
            } else {
                single_line(&primary.description)
            },
            ..Default::default()
        };
        entry.add_location(
            /*child*/ None,
            primary,
            &aliases,
            &directories,
            access,
            step.discovery_v2,
        );
        entries.push(entry);
    }
    entries.sort_by_cached_key(|entry| {
        (
            !entry.prioritized,
            entry.name.to_lowercase(),
            entry.id.clone(),
        )
    });
    entries
}

fn single_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[derive(Clone, Default)]
struct Entry {
    id: String,
    name: String,
    description: String,
    // Each printable route owns only the children that can be read through it.
    routes: BTreeMap<String, BTreeSet<String>>,
    prioritized: bool,
    roots: BTreeMap<String, String>,
    access: BTreeMap<String, bool>,
}

impl Entry {
    fn children(&self) -> BTreeSet<&str> {
        self.routes.values().flatten().map(String::as_str).collect()
    }

    fn add_route(&mut self, route: String, child: Option<&str>) {
        let children = self.routes.entry(route).or_default();
        if let Some(child) = child {
            children.insert(child.to_owned());
        }
    }

    fn add_location(
        &mut self,
        child: Option<&str>,
        skill: &SkillCatalogEntry,
        aliases: &AliasPlan,
        directories: &BTreeSet<&str>,
        access: &CatalogAccess,
        discovery_v2: bool,
    ) {
        self.prioritized |= matches!(
            skill.prompt_scope(),
            Some(
                codex_protocol::protocol::SkillScope::System
                    | codex_protocol::protocol::SkillScope::Admin
            )
        );
        if let Some(env) = skill.filesystem_environment(access.repository_environment.as_deref()) {
            access.record(self, env, &skill.id.0);
        }
        match skill.authority.kind {
            SkillSourceKind::Custom(_) => {
                self.add_route(format!("custom resource {}", skill.rendered_path()), child);
            }
            SkillSourceKind::Host => {
                let file = skill.rendered_path();
                let directory = skill.alias_root().filter(|root| {
                    directories.contains(root)
                        && file
                            .strip_prefix(root.trim_end_matches('/'))
                            .is_some_and(|suffix| suffix.starts_with('/'))
                });
                self.add_path(directory.unwrap_or(file), file, aliases, child);
            }
            SkillSourceKind::Cloud | SkillSourceKind::Executor => {
                let source = &skill.authority.kind;
                // An unusually long package can still be found by listing its
                // authority. A handle must never be cut into an unreadable prefix.
                let route = if child.is_none()
                    && approx_token_count(&format!("- {} [{source} {}]\n", self.name, skill.id.0))
                        <= ENTRY_TOKENS
                {
                    format!("{source} {}", skill.id.0)
                } else {
                    source.to_string()
                };
                self.add_route(route, child);
                // V2 lists only the canonical cloud package. Its executor installation is
                // addressable through that package, never through an executor list query.
                if discovery_v2 && skill.authority.kind == SkillSourceKind::Cloud {
                    for source in skill.sources.iter().filter(|source| {
                        source.enabled
                            && source.prompt_visible
                            && source.authority.kind == SkillSourceKind::Executor
                    }) {
                        self.add_route("executor via skills.installations".into(), child);
                        if let Some(env) = source.main_prompt.environment_id() {
                            access.record(self, env, &source.package.0);
                        }
                    }
                }
            }
        }
    }

    fn add_path(&mut self, path: &str, file: &str, aliases: &AliasPlan, child: Option<&str>) {
        if let Some(root) = aliases.root_for_locator(file)
            && let Some(suffix) = path.strip_prefix(root.value.trim_end_matches('/'))
            && (suffix.is_empty() || suffix.starts_with('/'))
        {
            self.roots.insert(root.name.clone(), root.value.to_string());
            self.add_route(format!("{}{suffix}", root.name), child);
        } else {
            self.add_route(path.to_owned(), child);
        }
    }
}
