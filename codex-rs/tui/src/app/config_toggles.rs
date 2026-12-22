//! Serialize hook and plugin toggles per backend and setting. A write stays on
//! the connection that started it, even when another editor takes focus.

use super::*;
use crate::backend_id::BackendId;
use crate::backend_id::ThreadViewId;
use crate::chatwidget::PluginChoice;
use crate::config_update::write_config_batch;
use codex_app_server_protocol::ConfigEdit;
use codex_app_server_protocol::MergeStrategy;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(super) enum Setting {
    Plugin(String),
    Hook(String),
}

pub(super) type PendingToggles = HashMap<(BackendId, Setting), Pending>;

pub(super) struct Pending {
    handle: AppServerRequestHandle,
    pub(super) sender: AppEventSender,
    // The most recent editor owns the result, even if its value matches the in-flight write.
    view: ThreadViewId,
    plugin: Option<Arc<PluginChoice>>,
    in_flight: bool,
    queued: Option<bool>,
}

#[derive(Debug)]
pub(crate) struct Saved {
    key: (BackendId, Setting),
    // Only a confirmed effective value can replace the picker's cached setting.
    result: Result<Option<bool>, String>,
}

impl Pending {
    fn write(&self, key: (BackendId, Setting)) {
        let enabled = self.in_flight;
        let handle = self.handle.clone();
        self.sender.send_when_ready(async move {
            let value = serde_json::json!({ "enabled": enabled });
            let (key_path, value) = match &key.1 {
                Setting::Plugin(id) => (format!("plugins.{id}"), value),
                Setting::Hook(id) => ("hooks.state".into(), serde_json::json!({ id: value })),
            };
            let edit = ConfigEdit {
                key_path,
                value,
                merge_strategy: MergeStrategy::Upsert,
            };
            // Reload as part of the write. A later ReloadUserConfig would follow focus.
            let result = write_config_batch(handle, vec![edit])
                .await
                .map(|response| match response.status {
                    WriteStatus::Ok => Some(enabled),
                    WriteStatus::OkOverridden => {
                        response.overridden_metadata?.effective_value["enabled"].as_bool()
                    }
                })
                .map_err(|err| match err.downcast_ref() {
                    // The full RPC error includes untyped server data.
                    Some(TypedRequestError::Server { source, .. }) => source.message.clone(),
                    Some(cause) => cause.to_string(),
                    None => err.to_string(),
                });
            AppEvent::ConfigToggleSaved(Saved { key, result })
        });
    }
}

impl App {
    pub(super) fn set_enabled(
        &mut self,
        server: &AppServerSession,
        setting: Setting,
        enabled: bool,
        plugin: Option<Arc<PluginChoice>>,
    ) {
        let owner = server.backend_id();
        let key = (owner, setting);
        let view = self.chat_widget.view_id().clone();
        if let Some(pending) = self.pending_toggles.get_mut(&key) {
            pending.queued = Some(enabled);
            pending.view = view;
            pending.plugin = plugin;
            return;
        }
        // Use the same FIFO as picker actions and catalog results, even when focus changes.
        let generation = self
            .backend_event_generations
            .entry(owner)
            .or_insert_with(Uuid::new_v4);
        let pending = Pending {
            handle: server.request_handle(),
            sender: self.app_event_tx.for_connection(owner, *generation),
            view,
            plugin,
            in_flight: enabled,
            queued: None,
        };
        pending.write(key.clone());
        self.pending_toggles.insert(key, pending);
    }

    pub(super) fn finish_config_toggle(&mut self, Saved { key, result }: Saved) {
        let Some(pending) = self.pending_toggles.get_mut(&key) else {
            return;
        };
        let editor = pending.view.clone();
        let cwd = pending.plugin.as_ref().map(|plugin| plugin.cwd.clone());
        if let Some(next) = pending.queued.take()
            && (result.is_err() || next != pending.in_flight)
        {
            pending.in_flight = next;
            pending.write(key.clone());
            if result.is_err() {
                return;
            }
        } else {
            self.pending_toggles.remove(&key);
        }

        let (owner, setting) = key;
        let selected = self.selected_backend_id();
        let widget = if result.is_ok() {
            if matches!(setting, Setting::Hook(_)) {
                return;
            }
            self.refresh_parked_plugin_inventory(owner);
            if selected != owner {
                return;
            }
            let widget = &mut self.thread_views.current_mut().chat_widget;
            widget.refresh_plugin_mentions();
            widget.refresh_connector_mentions(/*force_refresh*/ true);
            widget
        } else {
            let Some((_, view)) = self
                .thread_views
                .iter_including_voice_mut(&mut self.background_voice)
                .find(|(key, view)| {
                    key.map_or(selected, |key| key.backend_id) == owner
                        && view.chat_widget.view_id() == &editor
                })
            else {
                return;
            };
            &mut view.chat_widget
        };
        if let (Setting::Plugin(id), Some(cwd)) = (&setting, cwd) {
            widget.on_plugin_enabled_set(cwd, id, result);
        } else if let (Setting::Hook(_), Err(error)) = (setting, result) {
            widget.add_error_message(format!("Failed to update hook config: {error}"));
        }
    }
}
