//! Persists what the model has seen in this window. Ordinary steps append whole changed rows.
//! A full World State render (including compaction) starts a fresh catalog and budget.

use super::CatalogAccess;
use super::Entry;
use super::SkillCatalogLayout;
use super::budget;
use crate::catalog_delta::CatalogUsage;
use crate::catalog_delta::GrantStatus;
use crate::catalog_delta::RESTORED_SKILLS;
use crate::catalog_delta::REVALIDATE_SKILLS;
use crate::render::SkillMetadataBudget;
use crate::render_observability::CatalogSurface;
use crate::render_observability::record_catalog_render;
use crate::step_state::SkillsStepState;
use codex_extension_api::ExtensionMetrics;
use codex_extension_api::PreviousWorldStateSection;
use codex_extension_api::RenderedWorldStateFragment;
use codex_extension_api::WorldStateSectionContribution;
use codex_protocol::models::ContentItemMetadata;
use codex_protocol::models::input_text;
use codex_protocol::protocol::SKILLS_INSTRUCTIONS_CLOSE_TAG;
use codex_protocol::protocol::SKILLS_INSTRUCTIONS_OPEN_TAG;
use codex_utils_plugins::PluginIndex;
use serde::Deserialize;
use serde::Serialize;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;

const SNAPSHOT_VERSION: u8 = 1;

#[derive(Default, Deserialize, Serialize)]
struct CatalogSnapshot {
    #[serde(default)]
    version: u8,
    #[serde(default)]
    access: BTreeMap<String, Option<GrantStatus>>,
    entries: BTreeMap<String, Exposure>,
    roots: BTreeMap<String, String>,
    usage: CatalogUsage,
}

#[derive(Deserialize, Serialize)]
enum Exposure {
    Omitted,
    Shown(ShownRow),
}

#[derive(Deserialize, Serialize)]
struct ShownRow {
    line: String,
    ceiling: usize,
    children: BTreeSet<String>,
    routes: BTreeSet<String>,
    #[serde(default)]
    omitted_children: usize,
}

impl ShownRow {
    fn changed(&self, entry: &Entry, line: &str, layout: SkillCatalogLayout) -> bool {
        if line == self.line {
            return false;
        }
        let children = entry.children();
        if children.iter().all(|name| self.children.contains(*name))
            && entry.routes.keys().all(|route| self.routes.contains(route))
            && (children.len() < self.children.len()
                || entry.routes.len() < self.routes.len()
                || entry.omitted_children < self.omitted_children)
        {
            // Compare the new description with the originally published membership so
            // removals alone don't consume more of the window budget.
            return budget::Row::from_membership(
                entry,
                self.children.iter().map(String::as_str).collect(),
                self.routes.iter().map(String::as_str),
                self.omitted_children,
            )
            .line(layout, self.ceiling)
                != self.line;
        }
        true
    }
}

pub(crate) fn grouped_world_state_section(
    layout: SkillCatalogLayout,
    plugins: Arc<PluginIndex>,
    access: CatalogAccess,
    step: Arc<SkillsStepState>,
    budget: SkillMetadataBudget,
    include_usage: bool,
    metrics: Option<Arc<dyn ExtensionMetrics>>,
) -> WorldStateSectionContribution {
    WorldStateSectionContribution::new("grouped_skills", move |previous| {
        let mut snapshot = match previous {
            // A retained legacy catalog has no grouped snapshot. Publish one baseline on resume.
            PreviousWorldStateSection::Absent | PreviousWorldStateSection::Unknown => {
                CatalogSnapshot::default()
            }
            PreviousWorldStateSection::Known(value) => {
                let Ok(snapshot) = CatalogSnapshot::deserialize(value) else {
                    return (None, None);
                };
                if snapshot.version > SNAPSHOT_VERSION {
                    return (None, None);
                }
                snapshot
            }
        };
        // Unversioned grouped snapshots already carried usage. Preserve it on upgrade.
        snapshot.version = SNAPSHOT_VERSION;
        let entries = super::catalog_entries(&plugins, &step, &snapshot.roots, &access);
        let body = if snapshot.usage.cost(budget) == 0 {
            snapshot.initial(&entries, layout, budget, include_usage, metrics.as_deref())
        } else {
            snapshot.update(&entries, layout, budget)
        };
        let fragment = body.map(|body| {
            let wrapped =
                format!("{SKILLS_INSTRUCTIONS_OPEN_TAG}{body}{SKILLS_INSTRUCTIONS_CLOSE_TAG}");
            snapshot
                .usage
                .add(CatalogUsage::measure(|unit| unit.cost(&wrapped)));
            RenderedWorldStateFragment::new(
                "developer",
                (SKILLS_INSTRUCTIONS_OPEN_TAG, SKILLS_INSTRUCTIONS_CLOSE_TAG),
                input_text(body),
            )
            .with_metadata(ContentItemMetadata::skills())
        });
        (Some(serde_json::json!(snapshot)), fragment)
    })
    .with_window_prefix()
    .with_legacy_matcher(|role, text| {
        role == "developer"
            && text
                .trim()
                .strip_prefix(SKILLS_INSTRUCTIONS_OPEN_TAG)
                .is_some_and(|body| {
                    !crate::world_state::is_catalog_status(
                        body.trim_end_matches(SKILLS_INSTRUCTIONS_CLOSE_TAG),
                    )
                })
    })
}

impl CatalogSnapshot {
    fn publish(&mut self, entry: &Entry, line: String, ceiling: usize) {
        self.roots.extend(entry.roots.clone());
        for (id, granted) in &entry.access {
            self.access
                .entry(id.clone())
                .or_insert(granted.then_some(GrantStatus::Active));
        }
        let row = ShownRow {
            line,
            ceiling,
            children: entry.children().into_iter().map(str::to_owned).collect(),
            routes: entry.routes.keys().cloned().collect(),
            omitted_children: entry.omitted_children,
        };
        self.entries.insert(entry.id.clone(), Exposure::Shown(row));
    }

    fn append_access_notices(&mut self, entries: &[Entry], body: &mut String) {
        let current = entries
            .iter()
            .flat_map(|entry| &entry.access)
            .collect::<BTreeMap<_, _>>();
        let mut withdrawn = false;
        let mut restored = false;
        for (id, status) in &mut self.access {
            if status.is_none() {
                continue; // Already published without needing a temporary grant.
            }
            if let Some(granted) = current.get(id) {
                restored |= *status == Some(GrantStatus::Withdrawn);
                *status = granted.then_some(GrantStatus::Active);
            } else {
                withdrawn |= *status == Some(GrantStatus::Active);
                *status = Some(GrantStatus::Withdrawn);
            }
        }
        if withdrawn {
            body.push_str(REVALIDATE_SKILLS);
        }
        if restored {
            body.push_str(RESTORED_SKILLS);
        }
    }

    fn initial(
        &mut self,
        entries: &[Entry],
        layout: SkillCatalogLayout,
        budget: SkillMetadataBudget,
        include_usage: bool,
        metrics: Option<&dyn ExtensionMetrics>,
    ) -> Option<String> {
        let listing = budget::render(entries, layout, budget, include_usage);
        record_catalog_render(
            metrics,
            CatalogSurface::Window(layout),
            budget,
            &listing.report,
        );
        if let Some(metrics) = metrics {
            crate::render_observability::record_grouped_counts(
                metrics,
                layout,
                listing.plugin_rows,
                listing.printed_names,
            );
        }
        for entry in entries {
            if let Some(range) = listing.shown.get(entry.id.as_str()) {
                let line = &listing.body.as_ref()?[range.clone()];
                self.publish(entry, line.to_owned(), listing.ceiling);
            } else {
                self.entries.insert(entry.id.clone(), Exposure::Omitted);
            }
        }
        listing.body
    }

    fn update(
        &mut self,
        entries: &[Entry],
        layout: SkillCatalogLayout,
        budget: SkillMetadataBudget,
    ) -> Option<String> {
        let remaining = budget.limit().saturating_sub(self.usage.cost(budget));
        // Like the individual catalog, withdrawal and restoration must reach the model
        // even after all metadata space has been consumed. Charge them to future updates.
        let mut body = String::from("\n## Added or updated plugins and skills\n");
        let heading_len = body.len();
        self.append_access_notices(entries, &mut body);
        let (capacity, size) = budget::body_budget(budget.with_limit(remaining));
        let mut used = size(&body);
        for entry in entries {
            let previous = match self.entries.get(&entry.id) {
                Some(Exposure::Omitted) => continue,
                Some(Exposure::Shown(row)) => Some(row),
                None => None,
            };
            let start = body.len();
            for (name, path) in &entry.roots {
                if !self.roots.contains_key(name) {
                    body.push_str(&format!("- `{name}` = `{path}`\n"));
                }
            }
            let row = budget::Row::new(entry);
            let render = |cap| (row.line(layout, cap), cap);
            let overhead = size(&body[start..]);
            let fits = |(line, _): &(String, usize)| {
                line.len() <= codex_utils_string::approx_bytes_for_tokens(super::ENTRY_TOKENS)
                    && used + overhead + size(line) <= capacity
            };
            // Existing allocations stay stable even when other skills disappear.
            let fitted = match previous {
                Some(shown) => Some(render(shown.ceiling))
                    .filter(|result| shown.changed(entry, &result.0, layout) && fits(result)),
                None => budget::fit(super::ENTRY_TOKENS, render, fits),
            };
            let Some((line, ceiling)) = fitted else {
                body.truncate(start);
                continue;
            };
            used += overhead + size(&line);
            body.push_str(&line);
            self.publish(entry, line, ceiling);
        }
        (body.len() > heading_len).then_some(body)
    }
}

#[cfg(test)]
#[path = "world_state_tests.rs"]
mod tests;
