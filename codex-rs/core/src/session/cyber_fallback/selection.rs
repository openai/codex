//! Select an ordinary Blue-capable model from a single caller-scoped catalog snapshot.
//! Discovery is necessary but never sufficient. The host still authorizes every request.

use codex_analytics::ModelFallbackSkipReason as Skip;
use codex_protocol::openai_models::CatalogModel;
use codex_protocol::openai_models::DaybreakAvailability;
use codex_protocol::openai_models::InputModality;
use codex_protocol::openai_models::ModelInfo;
use codex_protocol::openai_models::ModelOrigin;
use codex_protocol::openai_models::ModelVisibility;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::openai_models::SavedDaybreakChoice;
use codex_protocol::openai_models::ensure_reasoning_effort_supported;
use codex_protocol::turn_input::CyberAccessProgram;
use std::collections::HashSet;

pub(super) const TARGET_PROGRAM: CyberAccessProgram = CyberAccessProgram::DaybreakBlue;

pub(super) struct Selection<'a> {
    pub source: &'a CatalogModel,
    pub program: Option<CyberAccessProgram>,
    pub saved_choice: SavedDaybreakChoice,
    pub effort: Option<&'a ReasoningEffort>,
    pub input_tokens: Option<i64>,
}

impl Selection<'_> {
    /// Only return a prepared candidate. A higher-ranked model that would
    /// change approval constraints must not mask a compatible alternative.
    pub(super) fn select<T>(
        self,
        catalog: Option<Vec<ModelInfo>>,
        mut prepare: impl FnMut(ModelInfo) -> Result<T, Skip>,
    ) -> Result<T, Skip> {
        if self.saved_choice == SavedDaybreakChoice::Off {
            return Err(Skip::DaybreakOff);
        }
        // Desktop also sends Standard when the model has no other program.
        if self.source.origin != ModelOrigin::Provider
            || !matches!(self.program, None | Some(CyberAccessProgram::Standard))
            || !ordinary_model(self.source)
        {
            return Err(Skip::SourceIneligible);
        }
        let mut catalog = catalog.ok_or(Skip::AccessUnknown)?;
        let mut slugs = HashSet::new();
        if catalog.iter().any(|model| !slugs.insert(&model.slug)) {
            return Err(Skip::AccessUnknown);
        }
        let current = catalog
            .iter()
            .find(|model| model.slug == self.source.slug)
            .ok_or(Skip::AccessUnknown)?;
        let access = current
            .available_access_programs
            .as_ref()
            .ok_or(Skip::AccessUnknown)?;
        if current.available_access_programs != self.source.available_access_programs {
            return Err(Skip::AccessUnknown);
        }
        if !ordinary_model(current)
            || access.cyber != [CyberAccessProgram::Standard]
            || access.daybreak_availability != DaybreakAvailability::UnavailableForModel
        {
            return Err(Skip::SourceIneligible);
        }

        let tokens = self
            .input_tokens
            .filter(|n| *n > 0)
            .ok_or(Skip::ContextLimit)?;
        if !fits_context(self.source, tokens) || !fits_context(current, tokens) {
            return Err(Skip::ContextLimit);
        }
        if !compatible_tools(self.source, current) {
            return Err(Skip::IncompatibleSettings);
        }
        // Same stable order as ModelsManager::build_available_models. Its
        // default is the first visible entry in this order.
        catalog.sort_by_key(|model| model.priority);
        // If none succeed, report why the highest-ranked Blue candidate failed.
        let mut first_rejection = None;
        for model in catalog {
            if model.slug == self.source.slug
                || !ordinary_model(&model)
                || !model
                    .available_access_programs
                    .as_ref()
                    .is_some_and(|programs| {
                        programs.daybreak_availability == DaybreakAvailability::Available
                            && programs.standard().is_some()
                            && programs.daybreak() == Some(TARGET_PROGRAM)
                    })
            {
                continue;
            }
            if !fits_context(&model, tokens) {
                first_rejection.get_or_insert(Skip::ContextLimit);
                continue;
            }
            if !compatible_tools(self.source, &model)
                || self.effort.is_some_and(|effort| {
                    ensure_reasoning_effort_supported(
                        &model.slug,
                        model.supported_reasoning_levels.iter().map(|p| &p.effort),
                        effort,
                    )
                    .is_err()
                })
            {
                first_rejection.get_or_insert(Skip::IncompatibleSettings);
                continue;
            }
            match prepare(model) {
                Ok(target) => return Ok(target),
                Err(skip) => {
                    first_rejection.get_or_insert(skip);
                }
            }
        }
        Err(first_rejection.unwrap_or(Skip::NoEligibleTarget))
    }
}

fn fits_context(model: &ModelInfo, tokens: i64) -> bool {
    model
        .usable_context_window()
        .is_some_and(|limit| tokens < limit)
        && model
            .auto_compact_token_limit()
            .is_some_and(|limit| tokens < limit)
}

// Per-step activation rebuilds the tool router, but the accepted turn retains
// its original tool instructions. Do not change the model-facing tool contract.
fn compatible_tools(source: &ModelInfo, target: &ModelInfo) -> bool {
    source.shell_type == target.shell_type
        && source.apply_patch_tool_type == target.apply_patch_tool_type
        && source.web_search_tool_type == target.web_search_tool_type
        && source.supports_search_tool == target.supports_search_tool
        && source.tool_mode == target.tool_mode
        && source.use_responses_lite == target.use_responses_lite
        && source.deferred_message_user_tools == target.deferred_message_user_tools
        && source.experimental_supported_tools == target.experimental_supported_tools
        && source.multi_agent_version == target.multi_agent_version
        && source.multi_agent_tools_in_code_mode == target.multi_agent_tools_in_code_mode
        && source.code_mode_all_tools_schema == target.code_mode_all_tools_schema
}

// As with the manual picker, an alias or specialty model can change
// routing or permission semantics independently of the visible choice.
fn ordinary_model(model: &ModelInfo) -> bool {
    model.visibility == ModelVisibility::List
        && model.model_specialty.is_none()
        && model.input_modalities.contains(&InputModality::Text)
        && !matches!(model.slug.as_str(), "" | "auto" | "gpt-reserve")
        && !model.slug.starts_with("codex-auto-")
        && !model.slug.starts_with("gpt-daybreak-")
}

#[cfg(test)]
#[path = "selection_tests.rs"]
mod tests;
