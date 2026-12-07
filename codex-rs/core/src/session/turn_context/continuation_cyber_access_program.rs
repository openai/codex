//! Carry explicit Cyber selection within live work owned by the same account and model.

use super::TurnContext;
use crate::CodexThread;
use crate::agent::helper_daybreak::Enrollment;
use crate::agent::helper_daybreak::turn::SavedProgramResolution;
use crate::cyber_access_program;
use crate::session::session::Session;
use codex_features::Feature;
use codex_login::AuthOwner;
use codex_model_provider::request_auth_owner;
use codex_protocol::turn_input::CyberAccessProgram;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// An explicit program captured for a live continuation on the same account and model.
#[derive(Debug)]
pub struct ContinuationCyberAccessProgram {
    program: CyberAccessProgram,
    owner: AuthOwner,
    model: String,
    provider_id: String,
}

/// One live admission, including a turn that deliberately left selection to the server.
#[derive(Clone, Debug)]
pub(crate) struct PredictionSource {
    turn_id: String,
    selection: Option<Arc<ContinuationCyberAccessProgram>>,
    invalidated: CancellationToken,
}

impl PredictionSource {
    pub(crate) fn invalidate_for_model_switch(&self, turn_id: &str) {
        if self.turn_id == turn_id && self.selection.is_some() {
            self.invalidated.cancel();
        }
    }
}

pub(crate) fn record_prediction_source(session: &Session, turn: &TurnContext) {
    let data = &session.services.thread_extension_data;
    if data.get::<Enrollment>().as_deref() != Some(&Enrollment::Root) {
        return;
    }
    // Explicit selections already carry the owner captured during turn preparation.
    // Goals can resolve a saved choice afterwards; check its original owner after capture.
    let saved = turn.extension_data.get::<SavedProgramResolution>();
    let selection = if saved.is_some() {
        ContinuationCyberAccessProgram::capture(session, turn).map(Arc::new)
    } else {
        turn.extension_data.get::<ContinuationCyberAccessProgram>()
    };
    if selection.as_ref().map(|selection| selection.program) != turn.cyber_access_program
        || saved.is_some_and(|resolution| resolution.validate().is_err())
    {
        data.remove::<PredictionSource>();
        return;
    }
    data.insert(PredictionSource {
        turn_id: turn.sub_id.clone(),
        selection,
        invalidated: CancellationToken::new(),
    });
}

impl ContinuationCyberAccessProgram {
    pub(super) fn capture(session: &Session, turn: &TurnContext) -> Option<Self> {
        session.services.thread_extension_data.get::<Enrollment>()?;
        let program = turn.cyber_access_program?;
        if !turn
            .config
            .features
            .enabled(Feature::DaybreakProgramPropagation)
        {
            return None;
        }
        Some(Self {
            program,
            owner: request_auth_owner(turn.provider.as_ref())?,
            model: turn
                .initial_settings
                .selected_collaboration_mode()
                .model()
                .to_string(),
            provider_id: turn.config.model_provider_id.clone(),
        })
    }

    /// Reuse the selection only while the current turn configuration still matches its source.
    pub async fn for_thread(&self, thread: &CodexThread) -> Option<CyberAccessProgram> {
        if !thread.daybreak_program_propagation_enrolled() {
            return None;
        }
        let state = thread.session.state.lock().await;
        let current = &state.session_configuration;
        let config = &current.original_config_do_not_use;
        if !config.features.enabled(Feature::DaybreakProgramPropagation)
            || config.model_provider_id != self.provider_id
            || current.step_settings.collaboration_mode.model() != self.model
            || request_auth_owner(current.provider.as_ref()).as_ref() != Some(&self.owner)
        {
            return None;
        }
        cyber_access_program::for_provider(config, Some(self.program))
    }
}

#[cfg(test)]
#[path = "prediction_source_tests.rs"]
mod tests;
