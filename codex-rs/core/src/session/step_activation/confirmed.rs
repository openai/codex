//! Apply only the settings the user approved, while the originating task is still active.

use super::LiveTurn;
use crate::config::edit::ConfigEditsBuilder;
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

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SettingsOutcome {
    Session,
    Saved,
    SaveFailed,
}

impl Session {
    pub(crate) async fn apply_confirmed_settings(
        &self,
        target: &LiveTurn,
        change: &ProposedSettings,
        defaults: Option<ConfigEditsBuilder>,
        cancellation: &CancellationToken,
    ) -> Result<SettingsOutcome, String> {
        // This write can outlive its cell. Shutdown drains publications after
        // cancelling the active turn and before closing the thread writer.
        let _publication = self.approval_publications.token();
        // Serialize only the commit. Other chats can keep working and showing
        // proposals while the user decides.
        let manager = self
            .services
            .local_agent_runtime
            .upgrade()
            .map_err(|e| e.to_string())?;
        let _commit = manager
            .settings_update
            .acquire()
            .await
            .unwrap_or_else(|_| unreachable!("settings update semaphore is never closed"));
        self.apply_live_settings(target, change, cancellation)
            .await?;

        let outcome = match defaults {
            None => SettingsOutcome::Session,
            Some(edits) => match edits.apply().await {
                Ok(()) => SettingsOutcome::Saved,
                Err(_) => SettingsOutcome::SaveFailed,
            },
        };
        if outcome == SettingsOutcome::Saved {
            // Reverting a turn rebuilds the runtime from the session's startup config.
            let mut state = self.state.lock().await;
            Arc::make_mut(&mut state.session_configuration.original_config_do_not_use)
                .multi_agent_v2
                .max_concurrent_threads_per_session = change.max_concurrent_subagents.get() + 1;
        }
        Ok(outcome)
    }

    async fn apply_live_settings(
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
