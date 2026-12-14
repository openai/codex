//! Resolve a helper or goal's saved Daybreak choice once, before its turn starts.
//! The existing turn program then travels with normal and compaction requests.
use super::Enrollment;
use super::SavedChoiceSource;
use super::SavedIntent;
use super::eligible_owner;
use super::saved_choice;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use codex_features::Feature;
use codex_login::AuthOwner;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::openai_models::ModelAccessPrograms;
use codex_protocol::openai_models::ModelInfo;
use codex_protocol::openai_models::SavedDaybreakChoice;
use codex_protocol::turn_input::CyberAccessProgram;

pub(super) const ACCOUNT_CHANGED: &str =
    "The account for this thread's saved Daybreak choice has changed.";

/// An implicit program stays bound to the account whose choice selected it.
pub(crate) struct SavedProgramResolution(Result<AuthOwner, String>);

impl SavedProgramResolution {
    pub(crate) fn validate(&self) -> CodexResult<()> {
        match &self.0 {
            Ok(owner) if owner.is_current() => Ok(()),
            Ok(_) => Err(CodexErr::InvalidRequest(ACCOUNT_CHANGED.to_owned())),
            Err(error) => Err(CodexErr::InvalidRequest(error.clone())),
        }
    }
}

/// The sending turn's account-bound selection, used only if the child's catalog is missing.
pub(crate) struct InheritedProgram(CyberAccessProgram);

impl InheritedProgram {
    pub(crate) fn from_turn(turn: &TurnContext) -> Option<Self> {
        // Only reuse a selection made from the very intent passed to the child.
        // An explicit override has independent, turn-scoped semantics.
        turn.extension_data.get::<SavedIntent>()?;
        turn.extension_data.get::<SavedProgramResolution>()?;
        turn.cyber_access_program.map(Self)
    }
}

/// A helper resolves automatic choices from saved intent on its own turn.
pub(crate) fn explicit_program_for_spawn(turn: &TurnContext) -> Option<CyberAccessProgram> {
    if turn
        .extension_data
        .get::<SavedProgramResolution>()
        .is_some()
    {
        None
    } else {
        turn.cyber_access_program
    }
}

/// The credential owner at admission, captured before preparing the new turn.
#[derive(Clone)]
pub(crate) struct DaybreakTurnAdmission {
    owner: AuthOwner,
    source: SavedChoiceSource,
}

impl DaybreakTurnAdmission {
    pub(crate) fn for_goal(session: &Session) -> Option<Self> {
        Some(Self {
            owner: eligible_owner(session)?,
            source: SavedChoiceSource::Goal,
        })
    }

    pub(crate) fn for_helper(session: &Session) -> Option<Self> {
        let enrollment = session.services.thread_extension_data.get::<Enrollment>()?;
        if *enrollment != Enrollment::NativeHelper {
            return None;
        }
        eligible_owner(session)
            .or_else(|| {
                let inherited = session
                    .services
                    .thread_extension_data
                    .get::<SavedIntent>()?;
                (!inherited.owner.is_current()).then(|| inherited.owner.clone())
            })
            .map(|owner| Self {
                owner,
                source: SavedChoiceSource::Helper,
            })
    }

    pub(crate) async fn capture_intent(&self, session: &Session, turn: &mut TurnContext) {
        let mut fallback = None;
        if !turn
            .config
            .features
            .enabled(Feature::DaybreakProgramPropagation)
            || turn.config.model_provider_id != codex_model_provider_info::OPENAI_PROVIDER_ID
            || !codex_model_provider::provider_uses_first_party_auth_path(turn.provider.info())
            || !turn
                .config
                .model_provider
                .supports_cyber_access_programs(&turn.config.model_provider_id)
        {
            return;
        }
        // Goals follow the foreground model rule. A helper's own saved choice stays strict.
        let programs = turn.model_info().available_access_programs.as_ref();
        let required = self.source == SavedChoiceSource::Goal
            && programs.is_some_and(ModelAccessPrograms::requires_daybreak);
        let (choice, owner) = match saved_choice(session, self.source).await {
            Ok(_) if required => (Ok(SavedDaybreakChoice::On), self.owner.clone()),
            Ok(Some(enabled)) => (
                Ok(SavedDaybreakChoice::from(Some(enabled))),
                self.owner.clone(),
            ),
            Ok(None) => {
                let Some(inherited) = session.services.thread_extension_data.get::<SavedIntent>()
                else {
                    return;
                };
                if turn.model_info().available_access_programs.is_none() {
                    fallback = session
                        .services
                        .thread_extension_data
                        .get::<InheritedProgram>()
                        .map(|program| program.0);
                }
                (inherited.choice.clone(), inherited.owner.clone())
            }
            Err(_) if turn.cyber_access_program.is_some() => return,
            Err(error) => (Err(error), self.owner.clone()),
        };
        if turn.cyber_access_program.is_none() {
            let resolution =
                if owner != self.owner || eligible_owner(session).as_ref() != Some(&self.owner) {
                    Err(ACCOUNT_CHANGED.to_owned())
                } else {
                    choice
                        .clone()
                        .and_then(|choice| select_program(turn.model_info(), choice))
                };
            let bound_owner = resolution.map(|program| {
                turn.cyber_access_program = program.or(fallback);
                owner.clone()
            });
            turn.extension_data
                .insert(SavedProgramResolution(bound_owner));
        }
        turn.extension_data.insert(SavedIntent { choice, owner });
    }
}

pub(crate) fn select_program(
    model: &ModelInfo,
    choice: SavedDaybreakChoice,
) -> Result<Option<CyberAccessProgram>, String> {
    let Some(programs) = model.available_access_programs.as_ref() else {
        return Ok(None);
    };
    let selected = programs.select_saved(choice);
    if selected.is_none() {
        match choice {
            SavedDaybreakChoice::On if !programs.cyber.is_empty() => {
                return Err(format!(
                    "Model {} does not advertise Daybreak support. Turn Daybreak off or choose a compatible model.",
                    model.slug
                ));
            }
            SavedDaybreakChoice::Off => {
                return Err(format!(
                    "Model {} does not advertise Standard. Choose a model that supports turning Daybreak off.",
                    model.slug
                ));
            }
            SavedDaybreakChoice::On | SavedDaybreakChoice::Unset => {}
        }
    }
    Ok(selected)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_metadata_and_unset_choice_preserve_implicit_selection() {
        let mut model = codex_models_manager::bundled_models_response()
            .unwrap()
            .models
            .remove(0);
        model.available_access_programs = None;
        assert_eq!(select_program(&model, SavedDaybreakChoice::Off), Ok(None));
        for cyber in [vec![], vec![CyberAccessProgram::DaybreakRed]] {
            model.available_access_programs = Some(ModelAccessPrograms {
                cyber,
                daybreak_availability: Default::default(),
            });
            assert_eq!(select_program(&model, SavedDaybreakChoice::Unset), Ok(None));
            assert!(
                select_program(&model, SavedDaybreakChoice::Off)
                    .unwrap_err()
                    .contains("does not advertise Standard")
            );
        }
    }
}
