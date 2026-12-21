//! Cache models by provider within one backend and account. Collaboration modes are shared.

use crate::backend_id::BackendId;
use codex_model_provider_info::ModelProviderInfo;
use codex_model_provider_info::uses_builtin_auth;
use codex_protocol::config_types::CollaborationModeMask;
use codex_protocol::openai_models::ModelPreset;
use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::MutexGuard;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use tokio::sync::Mutex;

/// Held during the config RPC. A confirmed or possible switch makes this backend's untagged model list
/// unsafe to apply for the rest of this TUI session, including after reconnecting.
pub(crate) type ProviderWrite = Arc<Mutex<bool>>;

// A custom gateway's label is cosmetic unless it selects built-in authentication.
pub(crate) fn is_display_rename(before: &str, after: &str) -> bool {
    !uses_builtin_auth(before) && !uses_builtin_auth(after)
}

pub(crate) fn same_catalog_source(before: &ModelProviderInfo, after: &ModelProviderInfo) -> bool {
    if before.name == after.name {
        return before == after;
    }
    is_display_rename(&before.name, &after.name)
        && *before
            == ModelProviderInfo {
                name: before.name.clone(),
                ..after.clone()
            }
}

pub(crate) const LUNA_RESERVE_MODEL: &str = "gpt-reserve";
pub(crate) const LUNA_MODEL: &str = "gpt-6-luna";

/// Check the destination provider’s models before migrating a fresh chat.
pub(crate) fn migrate_goals_for_new_chat(models: &[ModelPreset], model: Option<&str>) -> bool {
    model != Some(LUNA_RESERVE_MODEL) && models.iter().any(supports_persistent)
}

pub(crate) fn supports_persistent(model: &ModelPreset) -> bool {
    model.show_in_picker
        && model.model != LUNA_RESERVE_MODEL
        && model.supported_reasoning_efforts.iter().any(|option| {
            option.effort == codex_protocol::openai_models::ReasoningEffort::Persistent
        })
}

pub(crate) fn model_display_name(model: &str) -> &str {
    if model.eq_ignore_ascii_case(LUNA_RESERVE_MODEL) {
        "Luna Reserve"
    } else {
        model
    }
}

/// Format the GPT name like desktop, leaving provider suffixes such as (US cross-region) intact.
pub(crate) fn format_model_display_name(model: &str) -> String {
    let model = model_display_name(model);
    let (name, suffix) = model.split_at(model.find(char::is_whitespace).unwrap_or(model.len()));
    let Some((prefix, remainder)) = name.split_once('-') else {
        return model.to_string();
    };
    if !prefix.eq_ignore_ascii_case("gpt") || remainder.is_empty() {
        return model.to_string();
    }

    let mut segments = remainder.split('-');
    let first = segments.next().unwrap_or_default();
    let mut display_name = format!("GPT-{first}");
    let numeric_model = first
        .chars()
        .next()
        .is_some_and(|character| character.is_ascii_digit());
    for segment in segments {
        display_name.push(if numeric_model { ' ' } else { '-' });
        if segment.eq_ignore_ascii_case("oai") {
            display_name.push_str("OAI");
            continue;
        }

        let mut characters = segment.chars();
        if let Some(first_character) = characters.next() {
            display_name.extend(first_character.to_uppercase());
            display_name.push_str(characters.as_str());
        }
    }

    display_name.push_str(suffix);
    display_name
}

/// Shared by the connection, its request views and all thread pickers on this account.
/// The bootstrap provider identifies unscoped servers and the initial default. Changing
/// the default never changes which entry another thread reads.
#[derive(Debug, Clone, Default)]
pub(crate) struct ProviderCatalogs {
    pub(crate) bootstrap_provider: Option<String>,
    models_by_provider: Arc<StdMutex<HashMap<Option<String>, ModelSnapshot>>>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct ModelSnapshot {
    models: Arc<[ModelPreset]>,
    // An endpoint edit expires all views, including ones opened during the save.
    invalidated: Arc<AtomicBool>,
}

impl ProviderCatalogs {
    fn entries(&self) -> MutexGuard<'_, HashMap<Option<String>, ModelSnapshot>> {
        self.models_by_provider
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn new(provider: Option<String>, models: Vec<ModelPreset>) -> Self {
        let catalogs = Self {
            bootstrap_provider: provider.clone(),
            ..Self::default()
        };
        catalogs.insert(provider, models);
        catalogs
    }

    pub(crate) fn insert(
        &self,
        provider: Option<String>,
        models: Vec<ModelPreset>,
    ) -> ModelSnapshot {
        let mut entries = self.entries();
        let snapshot = entries.entry(provider).or_default();
        snapshot.models = models.into();
        snapshot.clone()
    }

    fn snapshot(&self, provider: &Option<String>) -> ModelSnapshot {
        self.entries().get(provider).cloned().unwrap_or_default()
    }

    pub(crate) fn models(&self, provider: &Option<String>) -> Arc<[ModelPreset]> {
        self.entries()
            .get(provider)
            .map(|entry| Arc::clone(&entry.models))
            .unwrap_or_default()
    }

    pub(crate) fn clear(&self) {
        self.entries().clear();
    }
}

/// A thread's view of the provider cache. Keep a snapshot for synchronous rendering
/// and apply thread-specific access checks without changing another thread's view.
#[derive(Debug, Clone)]
pub(crate) struct ModelCatalog {
    pub(crate) backend: Option<BackendId>,
    pub(crate) provider_write: ProviderWrite,
    provider: Option<String>,
    pub(crate) catalogs: ProviderCatalogs,
    snapshot: ModelSnapshot,
    scoped_models: Option<Arc<[ModelPreset]>>,
    pub(crate) retained_for_routing: bool,
    pub(crate) collaboration_modes: Vec<CollaborationModeMask>,
}

impl ModelCatalog {
    pub(crate) fn new(models: Vec<ModelPreset>, provider: Option<String>) -> Self {
        Self::from_catalogs(ProviderCatalogs::new(provider, models))
    }

    pub(crate) fn from_catalogs(catalogs: ProviderCatalogs) -> Self {
        let provider = catalogs.bootstrap_provider.clone();
        Self {
            snapshot: catalogs.snapshot(&provider),
            scoped_models: None,
            catalogs,
            retained_for_routing: false,
            provider,
            backend: None,
            provider_write: ProviderWrite::default(),
            collaboration_modes: Vec::new(),
        }
    }

    pub(crate) fn models(&self) -> &[ModelPreset] {
        if self.snapshot.invalidated.load(Ordering::Relaxed) {
            return &[];
        }
        self.scoped_models
            .as_deref()
            .unwrap_or(&self.snapshot.models)
    }

    pub(crate) fn models_mut(&mut self) -> &mut [ModelPreset] {
        Arc::make_mut(
            self.scoped_models
                .get_or_insert_with(|| Arc::clone(&self.snapshot.models)),
        )
    }

    pub(crate) fn set_models(&mut self, models: Vec<ModelPreset>) {
        self.retained_for_routing = false;
        self.scoped_models = None;
        self.snapshot = self.catalogs.insert(self.provider.clone(), models);
    }

    pub(crate) fn set_scoped_models(&mut self, models: Vec<ModelPreset>) {
        if models
            .iter()
            .all(|model| model.available_access_programs.is_none())
        {
            self.set_models(models);
            return;
        }
        let mut shared = models.clone();
        for model in &mut shared {
            model.available_access_programs = None;
        }
        self.set_models(shared);
        self.scoped_models = Some(models.into());
    }

    pub(crate) fn shares_cache(&self, other: &Self) -> bool {
        Arc::ptr_eq(
            &self.catalogs.models_by_provider,
            &other.catalogs.models_by_provider,
        )
    }

    pub(crate) fn snapshot_is_current(&self) -> bool {
        if self.snapshot.invalidated.load(Ordering::Relaxed) {
            return false;
        }
        let cached = self.catalogs.models(&self.provider);
        self.retained_for_routing
            || Arc::ptr_eq(&self.snapshot.models, &cached)
            || (self.snapshot.models.is_empty() && cached.is_empty())
    }

    pub(crate) fn provider(&self) -> Option<&str> {
        self.provider.as_deref()
    }

    pub(crate) fn select_provider(&mut self, provider: String) {
        self.retained_for_routing = false;
        self.provider = Some(provider);
        self.scoped_models = None;
        self.snapshot = self.catalogs.snapshot(&self.provider);
    }

    pub(crate) fn is_default_provider(&self) -> bool {
        self.provider == self.catalogs.bootstrap_provider
    }

    #[cfg(test)]
    pub(crate) fn default_models(&self) -> Vec<ModelPreset> {
        self.catalogs
            .models(&self.catalogs.bootstrap_provider)
            .to_vec()
    }

    // An unscoped list can belong to the edited provider if provider discovery timed out.
    pub(crate) fn affected_by_provider_edit(&self, id: &str) -> bool {
        self.provider().is_none_or(|provider| provider == id)
    }

    pub(crate) fn clear_provider_models(&self, id: &str) {
        let mut entries = self.catalogs.entries();
        for key in [Some(id.to_owned()), None] {
            if let Some(snapshot) = entries.remove(&key) {
                snapshot.invalidated.store(true, Ordering::Relaxed);
            }
        }
        if self.affected_by_provider_edit(id) {
            self.snapshot.invalidated.store(true, Ordering::Relaxed);
        }
    }

    pub(crate) fn clear_models(&mut self, except_provider: Option<&str>) {
        self.catalogs.clear();
        if except_provider.is_none() || except_provider != self.provider() {
            self.scoped_models = None;
            self.snapshot = ModelSnapshot::default();
        }
        self.retained_for_routing = !self.snapshot.models.is_empty();
    }

    // Once all editors have cleared their account caches, keep the active provider
    // usable by /new during refresh. The snapshot excludes thread-specific access.
    pub(crate) fn restore_routing_models(&self) {
        let mut entries = self.catalogs.entries();
        if self.retained_for_routing && !self.snapshot.invalidated.load(Ordering::Relaxed) {
            entries
                .entry(self.provider.clone())
                .or_insert_with(|| self.snapshot.clone());
        }
    }

    pub(crate) fn for_backend(
        mut self,
        backend: BackendId,
        writes: &mut HashMap<BackendId, ProviderWrite>,
    ) -> Self {
        self.backend = Some(backend);
        self.provider_write = writes.entry(backend).or_default().clone();
        self
    }

    pub(crate) fn provider_may_have_changed(&self) -> bool {
        self.provider_write
            .try_lock()
            .map_or(true, |changed| *changed)
    }

    pub(crate) fn with_collaboration_modes(mut self, modes: Vec<CollaborationModeMask>) -> Self {
        self.collaboration_modes = modes;
        self
    }

    pub(crate) fn try_list_models(&self) -> Result<Vec<ModelPreset>, Infallible> {
        Ok(self.models().to_vec())
    }

    pub(crate) fn display_name<'a>(&'a self, model: &'a str) -> &'a str {
        self.models()
            .iter()
            .find(|preset| preset.model == model)
            .map(|preset| preset.display_name.as_str())
            .unwrap_or_else(|| model_display_name(model))
    }
}
