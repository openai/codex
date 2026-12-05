//! Apply only the settings the user approved, while the originating task is still active.

use super::LiveTurn;
use crate::session::session::Session;
use serde::Deserialize;
use serde::Serialize;
use std::num::NonZeroUsize;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// The tool's allowlist. Only the user can choose the scope.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProposedSettings {
    pub(crate) max_concurrent_subagents: NonZeroUsize,
}

impl Session {
    pub(crate) async fn apply_confirmed_settings(
        &self,
        target: &LiveTurn,
        change: &ProposedSettings,
        cancellation: &CancellationToken,
    ) -> Result<(), String> {
        let active = self.active_turn.lock().await;
        if cancellation.is_cancelled()
            || !active
                .as_ref()
                .and_then(|a| a.task.as_ref())
                .is_some_and(|task| target.matches(task))
        {
            return Err("This proposal is no longer active.".into());
        }
        let turn = &target.turn;
        if !Arc::ptr_eq(&target.current, &turn.next_step_settings.load()) {
            return Err("Turn settings changed concurrently. Retry the update.".into());
        }
        let runtime = &self.services.local_agent_runtime;
        if runtime.subagent_limit(&turn.config, turn.multi_agent_version) != target.subagent_limit {
            return Err("The subagent limit changed. Request a new confirmation.".into());
        }
        runtime.set_subagent_limit(change.max_concurrent_subagents.get())
    }
}
