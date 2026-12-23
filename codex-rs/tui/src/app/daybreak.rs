//! Resolve per-turn Daybreak access and persist the user's selection.

use super::model_defaults::ModelSelectionScope;
use super::*;
use codex_protocol::turn_input::CyberAccessProgram;

impl App {
    pub(super) fn daybreak_program_for_turn(
        &self,
        thread_id: ThreadId,
        model: &str,
    ) -> Result<Option<CyberAccessProgram>, String> {
        let side_chat = self.chat_widget.side_conversation_active()
            || self.threads.side_threads.contains_key(&thread_id);
        let catalog = self.chat_widget.model_catalog();
        let models = catalog.models();
        let eligible = self.chat_widget.daybreak_account_eligible();
        if side_chat {
            return crate::daybreak::side_chat_program_for_turn(models, model, eligible);
        }
        crate::daybreak::program_for_turn(
            models,
            model,
            eligible,
            Some(self.chat_widget.daybreak_enabled_for_model(model)),
        )
    }

    pub(super) async fn switch_to_daybreak_model(
        &mut self,
        app_server: &mut AppServerSession,
        thread_id: ThreadId,
        model: String,
    ) {
        // The picker may outlive the thread or the catalog that supplied the offer.
        if self.active_thread_id() != Some(thread_id)
            || self.chat_widget.thread_id() != Some(thread_id)
            || self.chat_widget.cyber_policy_notice()
                != crate::daybreak::Notice::SwitchModel(model.clone())
        {
            return;
        }
        // Save first so a failed metadata update never changes the user's model.
        let was_enabled = self.chat_widget.daybreak_enabled;
        if !was_enabled {
            // Either write can lose its reply. Remember which model needs Daybreak off
            // until the switch or its rollback is confirmed.
            self.reconnect.interrupted_daybreak_switch = Some((
                app_server.backend_id().thread(thread_id),
                self.chat_widget.selected_model(),
            ));
            if !self
                .set_thread_daybreak(app_server, thread_id, /*enabled*/ true)
                .await
            {
                return;
            }
        }
        let effort = self.default_reasoning_effort_for_conversation_model(
            &model,
            self.chat_widget.current_reasoning_effort().as_ref(),
        );
        self.select_session_model(
            app_server,
            model.clone(),
            effort,
            /*service_tier*/ None,
            ModelSelectionScope::Session,
        )
        .await;
        if self.chat_widget.selected_model() == model {
            self.reconnect.interrupted_daybreak_switch = None;
            self.chat_widget.add_info_message(
                "Daybreak is on for this chat. Try your request again.".into(),
                /*hint*/ None,
            );
        } else if !was_enabled {
            self.set_thread_daybreak(app_server, thread_id, /*enabled*/ false)
                .await;
        }
    }

    pub(super) async fn set_thread_daybreak(
        &mut self,
        app_server: &mut AppServerSession,
        thread_id: ThreadId,
        enabled: bool,
    ) -> bool {
        if !self
            .chat_widget
            .config_ref()
            .features
            .enabled(Feature::CliDaybreak)
            || self.active_thread_id() != Some(thread_id)
        {
            return false;
        }
        if enabled
            && (!self.chat_widget.daybreak_account_eligible()
                || !crate::daybreak::available(self.chat_widget.model_catalog().models()))
        {
            self.chat_widget.add_error_message(
                "Daybreak availability could not be confirmed for this account.".into(),
            );
            return false;
        }
        match app_server
            .thread_read(thread_id, /*include_turns*/ false)
            .await
        {
            Ok(thread) if !thread.ephemeral => {
                if let Err(error) = app_server
                    .thread_metadata_update_daybreak(thread_id, enabled)
                    .await
                {
                    if enabled && !matches!(error, TypedRequestError::Transport { .. }) {
                        self.reconnect.interrupted_daybreak_switch = None;
                    }
                    self.chat_widget.add_error_message(format!(
                        "Failed to save Daybreak for this thread: {error}"
                    ));
                    return false;
                }
            }
            Ok(_) => {}
            Err(error) => {
                if enabled {
                    self.reconnect.interrupted_daybreak_switch = None;
                }
                self.chat_widget.add_error_message(format!(
                    "Failed to read the thread to save Daybreak: {error}"
                ));
                return false;
            }
        }
        if !enabled {
            self.reconnect.interrupted_daybreak_switch = None;
        }
        self.chat_widget.set_daybreak_enabled(enabled);
        if let Some(channel) = self.threads.thread_event_channels.get(&thread_id) {
            let mut store = channel.store.lock().await;
            if let Some(session) = store.session.as_mut() {
                session.daybreak_enabled = enabled;
            }
        }
        self.refresh_status_line();
        true
    }

    pub(super) async fn persist_daybreak_selection(
        &mut self,
        app_server: &mut AppServerSession,
        thread_id: ThreadId,
        enabled: bool,
    ) -> bool {
        if enabled && let Some(message) = self.chat_widget.daybreak_enable_error() {
            self.chat_widget.add_error_message(message);
            return false;
        }
        if !self
            .set_thread_daybreak(app_server, thread_id, enabled)
            .await
        {
            return false;
        }
        let edits = vec![crate::config_update::replace_config_value(
            "daybreak",
            serde_json::json!(enabled),
        )];
        match self
            .persist_model_defaults(
                app_server.request_handle(),
                edits,
                "default Daybreak preference",
            )
            .await
        {
            Ok(_) => match crate::config_update::read_effective_config(
                app_server.request_handle(),
                self.chat_widget
                    .config_ref()
                    .cwd
                    .to_string_lossy()
                    .into_owned(),
            )
            .await
            {
                Ok(response) => {
                    self.config.daybreak_enabled = response
                        .config
                        .additional
                        .get("daybreak")
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(false)
                }
                Err(error) => self.chat_widget.add_error_message(format!(
                    "Failed to read the default Daybreak preference: {error}"
                )),
            },
            Err(error) => self.chat_widget.add_error_message(format!(
                "Failed to save the default Daybreak preference: {error}"
            )),
        }
        self.chat_widget.add_info_message(
            format!(
                "Daybreak {}. Applies to new turns.",
                if enabled { "on" } else { "off" }
            ),
            /*hint*/ None,
        );
        true
    }
}
