//! Apply confirmed settings to this task and later turns. Report a save as
//! durable only after receiving the write acknowledgement.

use super::LiveTurn;
use super::check_legacy_turn_safety;
use crate::config::edit::ConfigEdit;
use crate::config::edit::ConfigEditsBuilder;
use crate::session::new_submission_id;
use crate::session::session::Session;
use crate::session::thread_settings;
use crate::session::turn_context::publish_next_step_settings;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::openai_models::ensure_reasoning_effort_supported;
use codex_utils_absolute_path::AbsolutePathBuf;
use futures::future::BoxFuture;
use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use toml_edit::value;

/// The detached commit keeps the manager's settings permit and a shutdown
/// publication until it finishes. A dropped host request may still take effect.
pub(crate) async fn await_settings_host<T>(
    request: BoxFuture<'_, codex_protocol::error::Result<T>>,
) -> Result<T, String> {
    tokio::time::timeout(Duration::from_secs(10), request)
        .await
        .map_err(|_| {
            "The settings host timed out. Check the current settings before retrying.".to_string()
        })?
        .map_err(|error| error.to_string())
}

/// Install an `Arc<dyn ThreadSettingsPersistence>` in thread extension data
/// when the host restores settings from the thread instead of a user config file.
/// Core calls this only for Save, after the confirmed values take effect.
pub trait ThreadSettingsPersistence: Send + Sync {
    /// Persist the supplied fields in submission order for this thread. Leave
    /// omitted fields unchanged and return success only after a durable write.
    ///
    /// Core may drop this future on timeout and submit another save. A cancelled
    /// save must either have no effect or stay ordered ahead of later writes.
    /// For example, once a later save of 20 succeeds, an earlier timed-out save
    /// of 16 must never restore 16. A retry can repeat the same values.
    fn save(
        &self,
        reasoning_effort: Option<ReasoningEffort>,
        max_concurrent_subagents: Option<NonZeroUsize>,
    ) -> BoxFuture<'_, codex_protocol::error::Result<()>>;
}

pub(crate) enum SettingsDestination {
    User(AbsolutePathBuf),
    Thread(Arc<dyn ThreadSettingsPersistence>),
}

impl SettingsDestination {
    async fn save(self, change: &ProposedSettings) -> SettingsOutcome {
        let saved = match self {
            Self::Thread(store) => await_settings_host(store.save(
                change.reasoning_effort.clone(),
                change.max_concurrent_subagents,
            ))
            .await
            .is_ok(),
            Self::User(file) => {
                let mut edits = Vec::new();
                if let Some(effort) = &change.reasoning_effort {
                    edits.push(ConfigEdit::SetPath {
                        segments: vec!["model_reasoning_effort".into()],
                        value: value(effort.as_str()),
                    });
                }
                if let Some(limit) = change.max_concurrent_subagents {
                    edits.push(ConfigEdit::SetSubagentLimit(limit));
                }
                ConfigEditsBuilder::for_config_path(file.as_ref())
                    .with_edits(edits)
                    .apply()
                    .await
                    .is_ok()
            }
        };
        if saved {
            SettingsOutcome::Saved
        } else {
            SettingsOutcome::SaveFailed
        }
    }
}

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
        defaults: Option<SettingsDestination>,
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
            Some(destination) => destination.save(change).await,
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

    async fn apply_live_settings(
        &self,
        target: &LiveTurn,
        change: &ProposedSettings,
        cancellation: &CancellationToken,
    ) -> Result<(), String> {
        let turn = &target.turn;
        // Validate and publish local changes under both locks. The host
        // checks the confirmed limit after both guards leave this scope.
        let (host, previous, next) = {
            let (mut active, mut state) = self.lock_active_with(&self.state).await;
            let running = active
                .as_mut()
                .filter(|_| !cancellation.is_cancelled())
                .and_then(|active| target.running_mut(active))
                .ok_or("This proposal is no longer active.")?;
            if !Arc::ptr_eq(&target.current, &turn.next_step_settings()) {
                return Err("Turn settings changed concurrently. Retry the update.".into());
            }
            if let Some(next) = change.max_concurrent_subagents
                && let Some(admission) = self.host_turn_admission()
            {
                let host = admission
                    .concurrency_limit()
                    .filter(|limit| limit.can_increase())
                    .ok_or("Host limit changes are unavailable.")?;
                let previous = target.subagent_limit.ok_or("Missing host limit.")?;
                if change.reasoning_effort.is_some() || next.get() < previous {
                    return Err("Expected a standalone subagent limit update.".into());
                }
                (host, previous, next)
            } else {
                let config = &mut state.session_configuration;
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
                        return Err(
                            "The subagent limit changed. Request a new confirmation.".into()
                        );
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
                    publish_next_step_settings(running, settings);
                    let after = notify.then(|| Self::build_effective_session_config(config));
                    drop(state);
                    drop(active);
                    self.emit_config_changed_contributors(before.as_ref(), after.as_ref());
                }
                return Ok(());
            }
        };

        if next.get() == previous {
            // Reconfirm the value before retrying persistence. An unchanged
            // limit must not issue another host increase.
            let current = await_settings_host(host.current()).await?.or_else(|| {
                self.services
                    .local_agent_runtime
                    .subagent_limit(&turn.config, turn.multi_agent_version)
            });
            if current != Some(previous) {
                return Err("The subagent limit changed. Request a new confirmation.".into());
            }
            return Ok(());
        }
        await_settings_host(host.increase(previous, next)).await
    }
}

#[cfg(test)]
#[path = "confirmed_tests.rs"]
mod tests;
