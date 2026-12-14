//! Immutable, policy-checked skill catalogs captured for one step.

use crate::HostSkillsSnapshot;
use crate::aliases::SkillCatalogAliases;
use crate::catalog::SkillAuthority;
use crate::catalog::SkillCatalog;
use crate::catalog::SkillCatalogEntry;
use crate::catalog::SkillPackageId;
use crate::catalog::SkillSourceKind;
use crate::catalog::merge_catalogs;
use codex_extension_api::ExtensionData;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::OnceLock;

/// Step consumers share the same policy-checked catalogs.
pub(crate) struct SkillsStepState {
    pub(crate) catalog_layout: codex_config::SkillCatalogLayout,
    pub(crate) discovery_v2: bool,
    pub(crate) tools_enabled: bool,
    pub(crate) catalog: SkillStepCatalog,
    pub(crate) host_catalog: Option<SkillCatalog>,
    pub(crate) host_reads: Option<HostReads>,
    pub(crate) cloud_status: CatalogStatus,
    pub(crate) config: crate::SkillsExtensionConfig,
}

impl SkillsStepState {
    // Tool exclusions are applied after step preparation, before rendering.
    pub(crate) fn pathless_host_skills(&self, step_store: &ExtensionData) -> bool {
        self.host_reads.is_some() && step_store.get::<crate::PathlessHostSkills>().is_some()
    }

    /// The settings tool may expose one otherwise explicit-only host skill for this step.
    pub(crate) fn is_skill_visible(&self, entry: &SkillCatalogEntry) -> bool {
        entry.is_model_visible()
            || (entry.enabled
                && entry.authority.kind == SkillSourceKind::Host
                && self
                    .host_reads
                    .as_ref()
                    .is_some_and(|reads| reads.settings.get() == Some(&entry.id)))
    }

    /// Resolve collisions against the whole visible step, before any plugin filter.
    /// The prompt and skills.list must give skills.read the same package handles.
    pub(crate) fn qualified_host_names(&self, entries: &[SkillCatalogEntry]) -> HashSet<String> {
        let mut taken = HashSet::new();
        for entry in self
            .catalog
            .merged
            .entries
            .iter()
            .filter(|entry| entry.is_model_visible())
        {
            taken.insert(entry.name.as_str());
            taken.insert(crate::tools::listed_name(&entry.name));
            taken.extend(entry.prompt_name.as_deref());
        }
        let mut qualified = HashSet::new();
        for entry in entries.iter().filter(|entry| self.is_skill_visible(entry)) {
            if !taken.insert(&entry.name) || entry.reserved_read_name() {
                qualified.insert(entry.name.clone());
            }
        }
        qualified
    }

    pub(crate) fn apply_host_read_names(&self, catalog: &mut SkillCatalog) {
        let qualified = self.qualified_host_names(&catalog.entries);
        for entry in &mut catalog.entries {
            if entry.authority.kind == SkillSourceKind::Host && qualified.contains(&entry.name) {
                entry.prompt_name = Some(entry.read_locator());
            }
        }
    }
}

pub(crate) struct HostReads {
    pub(crate) runtime: Arc<crate::HostSkillsRead>,
    pub(crate) snapshot: Option<Arc<HostSkillsSnapshot>>,
    // The settings tool can make its skill visible after step preparation.
    pub(crate) settings: OnceLock<SkillPackageId>,
}

/// Policy-checked, enabled skill routes for one step. Hidden skills remain explicitly readable.
#[derive(Debug)]
pub(crate) struct SkillStepCatalog {
    pub(super) merged: SkillCatalog,
    pub(crate) aliases: SkillCatalogAliases,
    pub(crate) cloud_plugin_names: HashMap<String, String>,
    /// None means no Cloud catalog was captured for this step.
    cloud_warnings: Option<Vec<String>>,
    executor_warnings: Vec<String>,
}

impl SkillStepCatalog {
    pub(crate) fn new(
        cloud: Option<SkillCatalog>,
        executor: SkillCatalog,
        discovery_v2: bool,
        aliases: SkillCatalogAliases,
    ) -> Self {
        let cloud_skill_count = cloud.as_ref().map(|catalog| catalog.entries.len());
        let executor_skill_count = executor.entries.len();
        let cloud_warnings = cloud.as_ref().map(|catalog| catalog.warnings.clone());
        let executor_warnings = executor.warnings.clone();
        let mut catalog = if discovery_v2 {
            merge_catalogs(cloud, executor)
        } else {
            let mut catalog = cloud.unwrap_or_default();
            catalog.is_partial |= executor.is_partial;
            catalog.entries.extend(executor.entries);
            catalog.warnings.extend(executor.warnings);
            catalog
        };
        catalog.entries.retain_mut(|entry| {
            if !entry.enabled {
                return false;
            }
            entry.sources.retain(|source| source.enabled);
            true
        });
        tracing::debug!(
            discovery_v2,
            ?cloud_skill_count,
            executor_skill_count,
            enabled_skill_count = catalog.entries.len(),
            warning_count = catalog.warnings.len(),
            "prepared step skill catalog"
        );
        Self {
            merged: catalog,
            aliases,
            cloud_plugin_names: HashMap::new(),
            cloud_warnings,
            executor_warnings,
        }
    }

    pub(crate) fn entries_for(
        &self,
        authority: SkillToolAuthoritySelector,
    ) -> impl Iterator<Item = &SkillCatalogEntry> + Clone {
        self.merged
            .entries
            .iter()
            .filter(move |entry| authority.matches(&entry.authority))
    }

    pub(crate) fn warnings_for(&self, authority: SkillToolAuthoritySelector) -> &[String] {
        match authority {
            SkillToolAuthoritySelector::Cloud => self.cloud_warnings.as_deref().unwrap_or_default(),
            SkillToolAuthoritySelector::Executor => &self.executor_warnings,
        }
    }

    /// Selects one authority from the prepared catalog without consulting thread state.
    pub(crate) fn select_from_catalog(
        &self,
        authority: SkillToolAuthoritySelector,
    ) -> SkillCatalog {
        SkillCatalog {
            is_partial: self.merged.is_partial,
            entries: self.entries_for(authority).cloned().collect(),
            warnings: self.warnings_for(authority).to_vec(),
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum SkillToolAuthoritySelector {
    Cloud,
    Executor,
}

impl From<SkillToolAuthoritySelector> for SkillSourceKind {
    fn from(selector: SkillToolAuthoritySelector) -> Self {
        match selector {
            SkillToolAuthoritySelector::Cloud => Self::Cloud,
            SkillToolAuthoritySelector::Executor => Self::Executor,
        }
    }
}

impl SkillToolAuthoritySelector {
    pub(crate) fn matches(self, authority: &SkillAuthority) -> bool {
        authority.kind == SkillSourceKind::from(self)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CatalogStatus {
    Unavailable,
    Disabled,
    Enabled,
}
