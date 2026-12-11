use std::num::NonZeroUsize;

/// Host-supplied configuration used by the skills extension.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SkillsExtensionConfig {
    /// Whether the available-skills catalog is included in model context.
    pub include_instructions: bool,
    /// Explicit override for the model’s catalog layout.
    pub catalog_layout: Option<codex_config::SkillCatalogLayout>,
    /// Whether skill additions and edits share a cumulative metadata budget until compaction.
    pub catalog_deltas_enabled: bool,
    /// Whether descriptions are omitted from rendered catalogs only.
    pub omit_descriptions: bool,
    /// Optional token budget override for the available-skills catalog.
    pub max_context_tokens: Option<NonZeroUsize>,
    /// Whether bundled skills are eligible for discovery.
    pub bundled_skills_enabled: bool,
    /// Whether cloud skills are discovered and exposed to the model.
    pub cloud_skill_enabled: bool,
}
