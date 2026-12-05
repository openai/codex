//! Apply a confirmed proposal to this task and later turns. Only a successful
//! save changes what the thread will restore when it is reopened.

use super::LiveTurn;
use super::check_legacy_turn_safety;
use crate::config::edit::ConfigEditsBuilder;
use crate::session::new_submission_id;
use crate::session::session::Session;
use crate::session::thread_settings;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::openai_models::ensure_reasoning_effort_supported;
use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use std::num::NonZeroUsize;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// The complete allowlist. The caller can propose values, but cannot set their scope.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProposedSettings {
    #[serde(default, deserialize_with = "present")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) reasoning_effort: Option<ReasoningEffort>,
    #[serde(default, deserialize_with = "present")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) max_concurrent_subagents: Option<NonZeroUsize>,
}

// Omission leaves a field alone. An explicit null is an invalid value.
fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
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
        if outcome == SettingsOutcome::Saved
            && let Some(limit) = change.max_concurrent_subagents
        {
            // Reverting a turn rebuilds the runtime from the session's startup config.
            let mut state = self.state.lock().await;
            Arc::make_mut(&mut state.session_configuration.original_config_do_not_use)
                .multi_agent_v2
                .max_concurrent_threads_per_session = limit.get() + 1;
        }
        if change.reasoning_effort.is_some() {
            // Take the persistence permit only after releasing the active turn.
            let _guard = thread_settings::acquire_persistence_lock(self).await;
            let snapshot = {
                let mut state = self.state.lock().await;
                let config = &mut state.session_configuration;
                // Only a confirmed edit can start another override, and those
                // are serialized. A newer client choice already cleared it.
                if outcome == SettingsOutcome::Saved {
                    Arc::make_mut(&mut config.step_settings).effort_before_override = None;
                }
                config.thread_settings_snapshot(&config.environments)
            };
            thread_settings::emit_applied(self, new_submission_id(), snapshot).await;
        }
        Ok(outcome)
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "check the active task and publish the whole proposal under the same locks"
    )]
    async fn apply_live_settings(
        &self,
        target: &LiveTurn,
        change: &ProposedSettings,
        cancellation: &CancellationToken,
    ) -> Result<(), String> {
        let turn = &target.turn;
        let active = self.active_turn.lock().await;
        let mut state = self.state.lock().await;
        let config = &mut state.session_configuration;
        if cancellation.is_cancelled()
            || !active
                .as_ref()
                .and_then(|a| a.task.as_ref())
                .is_some_and(|task| target.matches(task))
        {
            return Err("This proposal is no longer active.".into());
        }
        if !Arc::ptr_eq(&target.current, &turn.next_step_settings.load()) {
            return Err("Turn settings changed concurrently. Retry the update.".into());
        }
        let prepared = if let Some(effort) = &change.reasoning_effort {
            let chat = &config.step_settings.collaboration_mode;
            if !target.matches_chat_effort(chat) {
                return Err("The chat settings changed. Request a new confirmation.".into());
            }
            if let Some(catalog) = self.services.models_manager.refreshed_model_catalog()
                && let Some(model) = catalog.iter().find(|model| model.slug == chat.model())
            {
                ensure_reasoning_effort_supported(
                    &model.slug,
                    model
                        .supported_reasoning_levels
                        .iter()
                        .map(|level| &level.effort),
                    effort,
                )?;
            }
            let settings = target.current.with_effort(effort);
            self.validate_active_step_settings(
                turn,
                &settings,
                config,
                &self.services.turn_environments.selections(),
            )
            .map_err(|e| e.to_string())?;
            check_legacy_turn_safety(
                turn,
                &target.current,
                &settings,
                &config.original_config_do_not_use,
            )?;
            Some((effort, settings))
        } else {
            None
        };

        // The residency lock checks pending reservations before changing the
        // limit. Nothing after that check can reject the live update.
        if let Some(limit) = change.max_concurrent_subagents {
            let runtime = &self.services.local_agent_runtime;
            if runtime.subagent_limit(&turn.config, turn.multi_agent_version)
                != target.subagent_limit
            {
                return Err("The subagent limit changed. Request a new confirmation.".into());
            }
            runtime.set_subagent_limit(limit.get())?;
        }
        if let Some((effort, settings)) = prepared {
            let notify = !self.services.extensions.config_contributors().is_empty();
            let before = notify.then(|| Self::build_effective_session_config(config));
            let selected = Arc::make_mut(&mut config.step_settings);
            selected
                .effort_before_override
                .get_or_insert_with(|| selected.collaboration_mode.reasoning_effort());
            selected.collaboration_mode.settings.reasoning_effort = Some(effort.clone());
            turn.next_step_settings.store(Arc::new(settings));
            let after = notify.then(|| Self::build_effective_session_config(config));
            drop(state);
            drop(active);
            self.emit_config_changed_contributors(before.as_ref(), after.as_ref());
        }
        Ok(())
    }
}
