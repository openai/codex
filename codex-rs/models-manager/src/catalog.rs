//! Tracks the source of model metadata without changing the catalog wire or cache formats.

use std::borrow::Cow;
use std::collections::HashSet;

use codex_protocol::openai_models::ModelInfo;

use crate::cache::ModelsCacheEntry;

pub use codex_protocol::openai_models::CatalogModel;
pub use codex_protocol::openai_models::ModelOrigin;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CatalogSelection {
    CurrentSnapshot,
    Fallback,
    DiscoveryDisabled,
}

/// Keep the models and the decision that selected them in the same snapshot.
pub(crate) struct SelectedCatalog<'a> {
    pub selection: CatalogSelection,
    pub models: Cow<'a, [ModelInfo]>,
}

/// The effective catalog and the IDs in the unmerged provider response share one lock.
#[derive(Debug)]
pub(crate) struct CatalogState {
    pub entry: ModelsCacheEntry,
    pub provider_model_ids: HashSet<String>,
    // When discovery is optional, a denial clears the catalog identity so we can
    // show bundled models. Keep the denied identity to skip its stale disk cache.
    pub denied_identity: Option<String>,
    // Distinguishes a successfully loaded empty catalog from the initial bundled seed.
    pub initialized: bool,
    pub generation: u64,
}

impl CatalogState {
    pub fn bundled(entry: ModelsCacheEntry) -> Self {
        Self {
            entry,
            provider_model_ids: HashSet::new(),
            denied_identity: None,
            initialized: false,
            generation: 0,
        }
    }

    pub fn provider(entry: ModelsCacheEntry) -> Self {
        // Capture raw response IDs before merging, including when loading from disk cache.
        let provider_model_ids = entry
            .models
            .iter()
            .map(|model| model.slug.clone())
            .collect();
        Self {
            entry,
            provider_model_ids,
            denied_identity: None,
            initialized: true,
            generation: 0,
        }
    }

    pub fn model_origin(&self, selected: &SelectedCatalog<'_>, slug: &str) -> ModelOrigin {
        if selected.selection == CatalogSelection::CurrentSnapshot
            && self.provider_model_ids.contains(slug)
        {
            ModelOrigin::Provider
        } else {
            ModelOrigin::Bundled
        }
    }

    pub fn model_catalog(&self, selected: SelectedCatalog<'_>) -> Vec<CatalogModel> {
        selected
            .models
            .iter()
            .map(|model| CatalogModel {
                origin: self.model_origin(&selected, &model.slug),
                model: model.clone().into(),
            })
            .collect()
    }
}
