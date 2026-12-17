//! Projects policy-checked skills into the entries shown in a grouped skills catalog.

mod budget;
#[cfg(test)]
mod entries_tests;
mod visible;
use visible::VisibleSkillCatalog;
mod world_state;
pub(crate) use world_state::grouped_world_state_section;
#[cfg(test)]
#[path = "catalog_tests.rs"]
mod tests;

use codex_config::SkillCatalogLayout;
use codex_utils_plugins::PluginIndex;
use std::collections::BTreeMap;
use std::collections::BTreeSet;

use crate::aliases::AliasPlan;
use crate::catalog::SkillCatalog;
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
    omit_package_paths: bool,
    pathless_host: Option<SkillCatalog>,
}

impl CatalogAccess {
    pub(crate) fn for_step(
        input: &codex_extension_api::WorldStateContributionInput<'_>,
        step: &SkillsStepState,
    ) -> Self {
        let omit_package_paths = input
            .step_store
            .get::<crate::PathlessHostSkills>()
            .is_some();
        let mut pathless_host = step
            .host_catalog
            .as_ref()
            .filter(|_| step.pathless_host_skills(input.step_store))
            .cloned();
        if let Some(host) = &mut pathless_host {
            step.apply_host_read_names(host);
        }
        Self {
            omit_package_paths,
            pathless_host,
            grants: input.step_store.get::<crate::TurnSkillFilesystemGrants>(),
            repository_environment: match input.environments {
                [only] => Some(only.environment_id.clone()),
                _ => None,
            },
        }
    }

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
    let all_host = access
        .pathless_host
        .as_ref()
        .or(step.host_catalog.as_ref())
        .map_or(&[][..], |catalog| catalog.entries.as_slice());
    let host = all_host
        .iter()
        .filter(|skill| skill.is_model_visible())
        .collect::<Vec<_>>();
    let (aliases, directories) = if access.pathless_host.is_some() || host.is_empty() {
        Default::default()
    } else {
        let mut aliases = build_alias_plan(&host).unwrap_or_default();
        aliases.preserve_host_roots(published_roots);
        (aliases, discoverable_directories(all_host))
    };
    let catalog = VisibleSkillCatalog::new(plugins, step.catalog.merged.entries.iter().chain(host));
    // Count identities after grouping so multiple installations count as one plugin.
    let mut name_counts = BTreeMap::new();
    for plugin in &catalog.plugins {
        *name_counts.entry(plugin.name).or_insert(0) += 1;
    }
    let mut entries = Vec::with_capacity(catalog.plugins.len() + catalog.standalone_skills.len());
    for plugin in catalog.plugins {
        let mut entry = Entry {
            id: format!("plugin:{}", plugin.identity.as_str()),
            name: plugin.name.to_owned(),
            ambiguous_name: name_counts[plugin.name] > 1,
            description: single_line(plugin.description.unwrap_or_default()),
            prioritized: plugin.installed_by_default,
            ..Default::default()
        };
        for (child, locations) in plugin.skills {
            for location in locations {
                entry.add_location(Some(child), location, &aliases, &directories, access, step);
            }
        }
        entry.bound_routes();
        entries.push(entry);
    }
    if access.omit_package_paths {
        for skill in &catalog.standalone_skills {
            *name_counts.entry(&skill.name).or_insert(0) += 1;
        }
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
            ambiguous_name: access.omit_package_paths && name_counts[primary.name.as_str()] > 1,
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
            step,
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
    ambiguous_name: bool,
    description: String,
    // Keep membership by source even when skills.list makes its label redundant.
    routes: BTreeMap<String, BTreeSet<String>>,
    omitted_children: usize,
    prioritized: bool,
    roots: BTreeMap<String, String>,
    access: BTreeMap<String, bool>,
}

fn show_route(route: &str, ambiguous_name: bool) -> bool {
    ambiguous_name || !matches!(route, "host" | "cloud" | "executor")
}

fn plugin_label(count: usize) -> String {
    match count {
        0 => String::new(),
        1 => " (plugin, 1 skill)".to_owned(),
        _ => format!(" (plugin, {count} skills)"),
    }
}

impl Entry {
    fn children(&self) -> BTreeSet<&str> {
        self.routes.values().flatten().map(String::as_str).collect()
    }

    // A private sibling rules out directory discovery. Prefer the shortest complete
    // routes, including shared routes, over losing the entire plugin to a long list.
    fn bound_routes(&mut self) {
        if self.routes.len() < 2 {
            return;
        }
        let count = self.children().len();
        let header = format!("- {}{}\n", self.name, plugin_label(count));
        let capacity = codex_utils_string::approx_bytes_for_tokens(ENTRY_TOKENS);
        // Charge two bytes per separator and one extra for the surrounding " []".
        let cost = |route: &str| {
            if show_route(route, self.ambiguous_name) {
                route.len() + 2
            } else {
                0
            }
        };
        let route_bytes = self.routes.keys().map(|route| cost(route)).sum::<usize>();
        if route_bytes == 0 || header.len() + 1 + route_bytes <= capacity {
            return;
        }
        let mut routes = std::mem::take(&mut self.routes)
            .into_iter()
            .collect::<Vec<_>>();
        routes.sort_by_key(|(path, _)| cost(path));
        let mut used = header.len() + 1;
        for (route, skills) in routes {
            used += cost(&route);
            if used > capacity && !self.routes.is_empty() {
                break;
            }
            self.routes.insert(route, skills);
        }
        self.omitted_children = count - self.children().len();
        self.roots.retain(|alias, _| {
            self.routes.keys().any(|path| {
                path == alias
                    || path
                        .strip_prefix(alias.as_str())
                        .is_some_and(|rest| rest.starts_with('/'))
            })
        });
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
        step: &SkillsStepState,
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
            SkillSourceKind::Host if access.pathless_host.is_some() => {
                // skills.list cannot distinguish plugins that share a name.
                let show_child_handle = self.ambiguous_name
                    && step.catalog_layout == SkillCatalogLayout::DescriptionsAndNames;
                let show_standalone_handle = child.is_none() && skill.prompt_name.is_some();
                let route = if show_child_handle || show_standalone_handle {
                    let name = skill.prompt_name.as_deref().unwrap_or(&skill.name);
                    format!("skills.read {name}")
                } else {
                    "host".to_owned()
                };
                self.add_route(route, child);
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
                    && (!access.omit_package_paths || skill.reserved_read_name())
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
                if step.discovery_v2 && skill.authority.kind == SkillSourceKind::Cloud {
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
