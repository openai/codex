//! Persists config-panel preferences, applies live-safe values, and handles notification previews.

use super::*;
use crate::app_server_session::launch_value;
use crate::config_panel::ConfigPreference;
use crate::config_panel::ConfigToggle;
use crate::config_update::format_config_error;
use crate::legacy_core::config::ConfigTomlLoadResult;
use crate::legacy_core::config::load_config_toml_with_layer_stack;
use crate::local_settings::LocalSettings;
use codex_app_server_protocol::RequestId;
use codex_config::ConfigLayerStack;
use serde::de::IgnoredAny;

impl App {
    pub(super) async fn load_local_config(
        &self,
        cwd: Option<&AbsolutePathBuf>,
    ) -> std::io::Result<ConfigTomlLoadResult> {
        crate::boxed_future!(load_config_toml_with_layer_stack(
            &self.local_settings.codex_home,
            cwd,
            self.cli_kv_overrides.clone(),
            codex_config::ConfigLoadOptions {
                loader_overrides: self.loader_overrides.clone(),
                cloud_config_bundle: self.cloud_config_bundle.clone(),
                ..Default::default()
            },
        ))
        .await
    }

    pub(super) async fn load_local_settings(&self) -> Result<(LocalSettings, bool)> {
        // TUI preferences are local, so remote sessions reload them from the launch directory.
        let active_cwd = &self.chat_widget.config_ref().cwd;
        let cwd = if crate::uses_remote_workspace_or_environment(
            &self.app_server_target,
            &self.environment_manager,
        ) {
            &AbsolutePathBuf::relative_to_current_dir(&self.launch_cwd)?
        } else {
            active_cwd
        };
        let bootstrap = self
            .load_local_config(Some(cwd))
            .await
            .wrap_err_with(|| format!("Failed to rebuild config for cwd {}", cwd.display()))?;
        let mut settings = LocalSettings::from_bootstrap(
            &bootstrap,
            self.local_settings.codex_home.clone(),
            crate::system_motion::mode(),
        )?;
        // Closing the picker does not restart services or apply pending feature changes.
        settings.prefer_search_mcp = self.local_settings.prefer_search_mcp;
        // A different launch directory must not lift the active chat's opt-out.
        let show_raw_agent_reasoning = bootstrap
            .config_toml
            .show_raw_agent_reasoning
            .or(self.harness_overrides.show_raw_agent_reasoning)
            .unwrap_or(false)
            && (cwd == active_cwd || self.config.show_raw_agent_reasoning);
        Ok((settings, show_raw_agent_reasoning))
    }

    pub(super) async fn update_reasoning_summary(
        &mut self,
        server: &AppServerSession,
        requested: Option<codex_protocol::config_types::ReasoningSummary>,
    ) {
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            if self.reconnect.offline {
                color_eyre::eyre::bail!(
                    "Reconnect to the app server to change reasoning summaries"
                );
            }
            let handle = server.request_handle();
            if let Some(summary) = requested {
                handle
                    .request_typed::<IgnoredAny>(ClientRequest::ConfigBatchWrite {
                        request_id: RequestId::String(Uuid::new_v4().to_string()),
                        params: ConfigBatchWriteParams {
                            edits: vec![crate::config_update::replace_config_value(
                                "model_reasoning_summary",
                                serde_json::json!(summary),
                            )],
                            file_path: None,
                            expected_version: None,
                            reload_user_config: false,
                        },
                    })
                    .await?;
            }
            let cwd = super::startup::startup_config_cwd(
                self.chat_widget.config_ref(),
                server,
                &self.app_server_target,
                /*resumed_cwd*/ None,
            );
            let effective = crate::config_update::read_effective_config_if_supported(handle, cwd)
                .await?
                .ok_or_else(|| {
                    color_eyre::eyre::eyre!(
                        "Update the connected app server to change reasoning summaries"
                    )
                })?;
            let server_summary = effective.config.model_reasoning_summary;
            let (summary, fallback) = if matches!(
                &self.app_server_target,
                crate::AppServerTarget::Remote { .. } | crate::AppServerTarget::LocalDaemon { .. }
            ) {
                // /new falls back to cached launch layers if execution settings fail to load.
                let projected = |layers: &ConfigLayerStack| {
                    launch_value(layers, "model_reasoning_summary")
                        .and_then(|value| value.clone().try_into().ok())
                        .or(server_summary)
                };
                let fallback = projected(&self.config.config_layer_stack);
                let summary = self
                    .load_local_config(Some(&self.chat_widget.config_ref().cwd))
                    .await
                    .map_or(fallback, |local| projected(&local.config_layer_stack));
                (summary, fallback)
            } else {
                (server_summary, server_summary)
            };
            Ok::<_, color_eyre::Report>((summary, fallback))
        })
        .await
        .map_err(|_| color_eyre::eyre::eyre!("server timed out"))
        .and_then(std::convert::identity);
        match result {
            Ok((effective, fallback)) => {
                self.chat_widget.config_panel_reasoning_summary =
                    Some((server.backend_id(), effective));
                let notice = requested.map(|summary| {
                    if effective != Some(summary) {
                        "Saved · overridden by config or launch setting".into()
                    } else if effective != fallback {
                        "Saved · new chats may use cached settings if reload fails".into()
                    } else {
                        "Saved · applies to new chats".into()
                    }
                });
                self.chat_widget.refresh_config_panel(notice);
            }
            Err(error) => {
                let error = format!(
                    "Could not confirm reasoning summary setting: {}",
                    format_config_error(&error)
                );
                self.chat_widget.config_panel_reasoning_summary = None;
                let updated = self
                    .chat_widget
                    .refresh_config_panel(requested.map(|_| error.clone()));
                if requested.is_some() && !updated {
                    self.chat_widget.add_error_message(error);
                }
            }
        }
    }

    pub(super) async fn save_config_preference(
        &mut self,
        tui: &mut tui::Tui,
        preference: ConfigPreference,
    ) {
        let result =
            ConfigEditsBuilder::for_config_path(self.local_settings.user_config_path.as_path())
                .with_edits([preference.edit()])
                .apply()
                .await;
        if let Err(error) = result {
            self.chat_widget
                .refresh_config_panel(/*notice*/ Some(format!(
                    "Could not save: {}",
                    format_config_error(&error)
                )));
            return;
        }

        let resolved = match self.load_local_settings().await {
            Ok((settings, _)) => settings,
            Err(error) => {
                self.chat_widget
                    .refresh_config_panel(
                        /*notice*/ Some(format!("Saved, but could not reload: {error}")),
                    );
                return;
            }
        };

        preference.adopt(&mut self.local_settings.tui, &resolved.tui);
        self.chat_widget
            .apply_config_preference(preference, &resolved.tui);
        if matches!(
            preference,
            ConfigPreference::Toggle {
                setting: ConfigToggle::Notifications,
                ..
            }
        ) && !ConfigToggle::Notifications.enabled(&resolved.tui)
        {
            self.chat_widget.pending_notification = None;
            self.config_notification_test_pending = None;
        }
        self.local_settings.custom_notification_filters = resolved.custom_notification_filters;
        self.chat_widget.local_settings.custom_notification_filters =
            resolved.custom_notification_filters;
        preference.adopt(&mut self.chat_widget.config_panel_tui, &resolved.tui);
        if matches!(
            preference,
            ConfigPreference::Toggle {
                setting: ConfigToggle::StatusLineColors,
                ..
            }
        ) {
            self.refresh_status_line();
        }
        if matches!(preference, ConfigPreference::NotificationCondition(_)) {
            tui.set_notification_condition(self.local_settings.tui.notification_settings.condition);
        }
        let effective = match preference {
            ConfigPreference::Toggle { setting, enabled } => {
                setting.enabled(&resolved.tui) == enabled
            }
            ConfigPreference::CopyOnSelect(mode) => resolved.tui.copy_on_select == mode,
            ConfigPreference::MouseScrollSpeed(speed) => {
                resolved.tui.mouse_scroll_speed == Some(speed)
            }
            ConfigPreference::NotificationCondition(condition) => {
                resolved.tui.notification_settings.condition == condition
            }
            ConfigPreference::RightClickPaste(mode) => resolved.tui.right_click_paste == mode,
            ConfigPreference::SessionPickerLayout(mode) => {
                resolved.tui.session_picker_view.unwrap_or_default() == mode
            }
            ConfigPreference::ResumeDirectory(mode) => resolved.tui.resume_cwd == mode,
        };
        let notice = if !effective {
            Some("Saved · overridden by config or system setting")
        } else if matches!(
            preference,
            ConfigPreference::Toggle {
                setting: ConfigToggle::StartInVimMode,
                ..
            }
        ) {
            Some("Saved · applies to new composers")
        } else {
            None
        };
        let notice = notice.map(str::to_string);
        if effective {
            self.chat_widget
                .refresh_config_panel_after_effective_save(notice, preference);
        } else {
            self.chat_widget.refresh_config_panel(notice);
        }
        tui.frame_requester().schedule_frame();
    }
}

impl App {
    pub(super) fn schedule_config_notification_test(&mut self) {
        if self.config_notification_test_pending.is_some() {
            self.chat_widget.refresh_config_panel(/*notice*/ Some(
                "Test already scheduled · switch apps".into(),
            ));
            return;
        }
        self.config_notification_test_generation = self
            .config_notification_test_generation
            .wrapping_add(/*rhs*/ 1);
        let generation = self.config_notification_test_generation;
        self.config_notification_test_pending = Some(generation);
        self.chat_widget.refresh_config_panel(
            /*notice*/ Some("Test scheduled in 5s · switch apps".into()),
        );
        let tx = self.app_event_tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(/*secs*/ 5)).await;
            tx.send(AppEvent::SendConfigTestNotification { generation });
        });
    }

    pub(super) fn send_config_notification_test(&mut self, tui: &mut tui::Tui, generation: u64) {
        if self.config_notification_test_pending != Some(generation) {
            return;
        }
        self.config_notification_test_pending = None;
        let notice = if !tui.notify_test("Codex notification test") {
            "Could not send test · check terminal connection"
        } else if tui.is_terminal_focused()
            && let Some(notice) =
                crate::terminal_capabilities::NotificationCapabilities::detect().focused_notice
        {
            notice
        } else {
            "Test sent · check terminal/system settings"
        };
        if !self
            .chat_widget
            .refresh_config_panel(/*notice*/ Some(notice.into()))
        {
            self.chat_widget
                .add_info_message(notice.into(), /*hint*/ None);
        }
        tui.frame_requester().schedule_frame();
    }
}

#[cfg(test)]
#[path = "config_panel_tests.rs"]
mod tests;
