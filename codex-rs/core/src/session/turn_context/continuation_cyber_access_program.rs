//! Record the Cyber program selected at turn admission for Composer predictions.

use super::TurnContext;
use crate::agent::helper_daybreak::Enrollment;
use crate::agent::helper_daybreak::turn::SavedProgramResolution;
use crate::session::session::Session;
use codex_features::Feature;
use codex_model_provider::request_auth_owner;
use codex_protocol::turn_input::CyberAccessProgram;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// The program captured for a prediction source turn.
#[derive(Debug)]
pub(super) struct ContinuationCyberAccessProgram {
    program: CyberAccessProgram,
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
    // Explicit selections are captured during turn preparation.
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
        request_auth_owner(turn.provider.as_ref())?;
        Some(Self { program })
    }
}

#[cfg(test)]
#[path = "prediction_source_tests.rs"]
mod tests;
