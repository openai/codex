//! Account-scoped Daybreak eligibility and per-turn program selection.
//! Pending or failed discovery never implies access.

use codex_protocol::openai_models::MODEL_SPECIALTY_CYBER;
use codex_protocol::openai_models::ModelAccessPrograms;
use codex_protocol::openai_models::ModelPreset;
use codex_protocol::turn_input::CyberAccessProgram;

/// Side chats always use Standard. Omitting a program on a Daybreak-only
/// model would allow the server to choose Daybreak for the user.
pub(crate) fn side_chat_program_for_turn(
    models: &[ModelPreset],
    model: &str,
    eligible_account: bool,
) -> Result<Option<CyberAccessProgram>, String> {
    if models
        .iter()
        .find(|entry| entry.model == model)
        .and_then(|entry| entry.available_access_programs.as_ref())
        .is_some_and(ModelAccessPrograms::requires_daybreak)
    {
        return Err(format!(
            "{model} requires Daybreak. Side chats need a model with Standard access."
        ));
    }
    program_for_turn(models, model, eligible_account, Some(false))
}

pub(crate) fn program_for_turn(
    models: &[ModelPreset],
    model: &str,
    eligible_account: bool,
    enabled: Option<bool>,
) -> Result<Option<CyberAccessProgram>, String> {
    if !eligible_account {
        return if enabled == Some(true) {
            Err("Daybreak requires the OpenAI provider with either ChatGPT sign-in or an API key with Daybreak support enabled. Turn it off to continue.".into())
        } else {
            Ok(None)
        };
    }
    let programs = models
        .iter()
        .find(|entry| entry.model == model)
        .and_then(|entry| entry.available_access_programs.as_ref())
        .filter(|programs| !programs.cyber.is_empty());
    let Some(programs) = programs else {
        // Missing discovery metadata preserves the server's automatic treatment.
        return Ok(None);
    };
    if enabled.unwrap_or_else(|| programs.requires_daybreak()) {
        programs
            .daybreak()
            .map(Some)
            .ok_or_else(|| format!("Daybreak support for model {model} could not be confirmed by the connected server. Use /daybreak to turn it off, or choose a compatible model and server."))
    } else {
        programs.standard().map(Some).ok_or_else(|| {
            format!("{model} requires Daybreak. Choose a model with Standard access.")
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Notice {
    Apply,
    Astra,
    Disabled,
    Enabled,
    SwitchModel(String),
}

pub(crate) fn notice_for_setting(
    models: &[ModelPreset],
    model: &str,
    enabled: bool,
    can_switch_model: bool,
) -> Notice {
    let programs = models
        .iter()
        .find(|entry| entry.model == model)
        .and_then(|entry| entry.available_access_programs.as_ref());
    if programs.is_some_and(|p| p.standard().is_some() && p.daybreak().is_none()) {
        // Prefer the visible Blue default, then picker order. Specialty models can change permissions.
        let target = models
            .iter()
            .filter(|candidate| {
                candidate.show_in_picker
                    && candidate.model_specialty.as_deref() != Some(MODEL_SPECIALTY_CYBER)
                    && !matches!(
                        candidate.model.as_str(),
                        "auto"
                            | "gpt-daybreak-blue-latest"
                            | "gpt-daybreak-red-latest"
                            | crate::model_catalog::LUNA_RESERVE_MODEL
                    )
                    && !candidate.model.starts_with("codex-auto-")
                    && candidate
                        .available_access_programs
                        .as_ref()
                        .and_then(ModelAccessPrograms::daybreak)
                        == Some(CyberAccessProgram::DaybreakBlue)
            })
            .min_by_key(|candidate| !candidate.is_default);
        if can_switch_model && let Some(target) = target {
            return Notice::SwitchModel(target.model.clone());
        }
        if !enabled && matches!(model, "gpt-6-astra" | "gpt-6-astra-wm") {
            return Notice::Astra;
        }
    }
    if enabled {
        Notice::Enabled
    } else if programs.and_then(ModelAccessPrograms::daybreak).is_some() {
        Notice::Disabled
    } else {
        Notice::Apply
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DaybreakSupport {
    Optional,
    Required,
    StandardOnly,
    Unknown,
}

impl DaybreakSupport {
    pub(crate) fn for_model(model: &ModelPreset) -> Self {
        let Some(programs) = &model.available_access_programs else {
            return Self::Unknown;
        };
        match (programs.daybreak(), programs.standard()) {
            (Some(_), Some(_)) => Self::Optional,
            (Some(_), None) => Self::Required,
            (None, Some(_)) => Self::StandardOnly,
            (None, None) => Self::Unknown,
        }
    }

    pub(crate) fn supported(self) -> bool {
        matches!(self, Self::Optional | Self::Required)
    }
}

pub(crate) fn available(models: &[ModelPreset]) -> bool {
    models
        .iter()
        .any(|model| DaybreakSupport::for_model(model).supported())
}

/// Missing or empty program lists do not establish that the account lacks access.
pub(crate) fn availability(models: &[ModelPreset]) -> Option<bool> {
    if available(models) {
        return Some(true);
    }
    (!models.is_empty()
        && models
            .iter()
            .all(|model| DaybreakSupport::for_model(model) == DaybreakSupport::StandardOnly))
    .then_some(false)
}

#[cfg(test)]
#[path = "daybreak_tests.rs"]
mod tests;
