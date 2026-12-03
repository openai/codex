//! Look up models and check effort support in the caller's eligible catalog.

use super::ModelPreset;
use super::ReasoningEffort;

/// Find an exact model name. Hidden models remain selectable, but only visible
/// names are suggested on failure. Callers filter out ineligible models first.
pub fn find_model<'a>(
    models: impl Iterator<Item = &'a ModelPreset> + Clone,
    requested: &str,
    max_suggestions: usize,
) -> Result<&'a ModelPreset, Vec<&'a str>> {
    models
        .clone()
        .find(|model| model.model == requested)
        .ok_or_else(|| {
            models
                .filter(|model| model.show_in_picker)
                .take(max_suggestions)
                .map(|model| model.model.as_str())
                .collect()
        })
}

/// Ensure the model advertises the exact requested reasoning effort.
pub fn ensure_reasoning_effort_supported<'a>(
    model: &str,
    supported: impl Iterator<Item = &'a ReasoningEffort> + Clone,
    requested: &ReasoningEffort,
) -> Result<(), String> {
    if supported.clone().any(|effort| effort == requested) {
        return Ok(());
    }
    let supported = supported
        .map(ReasoningEffort::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    Err(format!(
        "Reasoning effort `{requested}` is not supported for model `{model}`. Supported reasoning efforts: {supported}"
    ))
}

#[cfg(test)]
#[path = "catalog_selection_tests.rs"]
mod tests;
