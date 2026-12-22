//! Captures interrupted turns for daemon recovery and restores persisted turn attribution.
//! Callers must flush the rollout after capturing a live turn before persisting its snapshot.

use super::Session;
use crate::state::RunningTurn;
use crate::state::TurnKind;
use codex_protocol::protocol::EnvironmentConfigState;
use codex_protocol::protocol::TurnEnvironmentSelection;

/// The initial input and turn-start injections have entered the rollout writer.
pub(super) struct RecordedTurnInput;

impl RunningTurn {
    /// A flush can capture this turn's startup input even while later mail is in flight.
    pub(super) fn is_recovery_candidate(&self) -> bool {
        self.kind == TurnKind::Regular
            && !self.cancellation_token.is_cancelled()
            && self
                .turn_context
                .extension_data
                .get::<RecordedTurnInput>()
                .is_some()
    }
}

impl Session {
    pub(crate) async fn recovered_turn_start_options(
        &self,
        turn_id: &str,
    ) -> crate::TurnStartOptions {
        self.state
            .lock()
            .await
            .recovered_turn_start_options(turn_id)
    }

    /// Captures a regular turn only after its input is recorded. The caller must flush the rollout.
    pub(crate) async fn interrupted_turn(
        &self,
    ) -> Option<(String, crate::TurnStartOptions, TurnEnvironmentSelection)> {
        let active = self.active_turn.lock().await;
        let running = active.as_ref()?.running()?;
        if !running.is_recovery_candidate() {
            return None;
        }
        let context = &running.turn_context;
        let settings = context.next_step_settings.load();
        let environments = self.services.turn_environments.snapshot_now();
        // Remote identities/configuration are not persisted across daemon restarts.
        // TODO(anp): Persist and restore the full selection when recovering interrupted turns.
        if environments.registrations().len() != 1 {
            return None;
        }
        let environment = environments.single_local_environment()?.selection();
        if environment.config != EnvironmentConfigState::FromThread {
            return None;
        }
        Some((
            context.sub_id.clone(),
            crate::TurnStartOptions {
                client_turn_id: context.client_turn_id.clone(),
                final_output_json_schema: context.final_output_json_schema.clone(),
                service_tier: Some(settings.service_tier.clone().unwrap_or_else(|| {
                    codex_protocol::config_types::SERVICE_TIER_DEFAULT_REQUEST_VALUE.to_string()
                })),
                prompt_cache_ttl: context.prompt_cache_ttl,
                cyber_access_program: context.cyber_access_program,
                ..Default::default()
            },
            environment,
        ))
    }
}
