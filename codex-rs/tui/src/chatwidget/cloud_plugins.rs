//! Presents account-installed Cloud plugins using the composer's mention inventory.

use super::ChatWidget;
use crate::app_event::AppEvent;
use crate::bottom_pane::SelectionItem;
use crate::bottom_pane::SelectionViewParams;
use codex_plugin::PluginCapabilitySummary;

const CLOUD_PLUGINS_VIEW_ID: &str = "cloud-plugins";
const CLOUD_PLUGINS_LOADING_VIEW_ID: &str = "cloud-plugins-loading";

impl ChatWidget {
    pub(super) fn open_cloud_plugins_popup(&mut self) {
        let params = self.cloud_plugins_popup_params(Ok(None));
        self.bottom_pane.show_selection_view(params);
    }

    pub(crate) fn on_cloud_plugin_mentions_loaded(
        &mut self,
        result: color_eyre::Result<Option<Vec<PluginCapabilitySummary>>>,
    ) {
        let error = result.as_ref().err();
        let sign_in_changed = error.is_some_and(Self::cloud_sign_in_changed);
        let error = error.map(|error| {
            if sign_in_changed {
                "Your ChatGPT sign-in changed. Reopen Cloud to load plugins.".to_string()
            } else {
                format!("{error:#}")
            }
        });
        self.on_plugin_mentions_loaded(result);
        if self.bottom_pane.has_active_modal() {
            if sign_in_changed && let Some(message) = &error {
                let params = self.cloud_plugins_popup_params(Err(message.clone()));
                self.bottom_pane
                    .replace_selection_view_if_present(CLOUD_PLUGINS_VIEW_ID, params);
            }
            let plugins = self.plugins_for_mentions().unwrap_or_default();
            let params = self.cloud_plugins_popup_params(error.map_or(Ok(Some(plugins)), Err));
            self.bottom_pane
                .replace_selection_view_if_present(CLOUD_PLUGINS_LOADING_VIEW_ID, params);
        }
    }

    pub(crate) fn show_cached_cloud_plugins(&mut self) {
        let params = self
            .cloud_plugins_popup_params(Ok(Some(self.plugins_for_mentions().unwrap_or_default())));
        self.bottom_pane.show_selection_view(params);
    }

    pub(crate) fn open_cloud_plugin_detail(&mut self, plugin_id: &str) {
        let Some(thread_id) = self.thread_id else {
            return;
        };
        let Some(plugin) = self
            .plugins_for_mentions()
            .unwrap_or_default()
            .iter()
            .find(|plugin| plugin.config_name == plugin_id)
        else {
            self.show_cached_cloud_plugins();
            return;
        };
        self.bottom_pane.show_selection_view(SelectionViewParams {
            view_id: Some(CLOUD_PLUGINS_VIEW_ID),
            title: Some(plugin.display_name.clone()),
            subtitle: plugin.description.clone(),
            items: vec![SelectionItem {
                name: "Back to plugins".to_string(),
                description: Some("Return to the plugin list".to_string()),
                actions: vec![Box::new(move |tx| {
                    tx.send(AppEvent::OpenCloudPluginsList { thread_id })
                })],
                dismiss_on_select: true,
                ..Default::default()
            }],
            ..SelectionViewParams::picker()
        });
    }

    fn cloud_plugins_popup_params(
        &self,
        result: Result<Option<&[PluginCapabilitySummary]>, String>,
    ) -> SelectionViewParams {
        // Attachment refreshes plugin mentions once rows can target the new thread.
        let result = result.map(|plugins| plugins.filter(|_| self.thread_id.is_some()));
        let mut params = SelectionViewParams {
            view_id: matches!(result, Ok(None)).then_some(CLOUD_PLUGINS_LOADING_VIEW_ID),
            title: Some("Cloud plugins".to_string()),
            ..Default::default()
        };
        if let Ok(Some(plugins)) = &result
            && let Some(thread_id) = self.thread_id
            && !plugins.is_empty()
        {
            params.view_id = Some(CLOUD_PLUGINS_VIEW_ID);
            params.subtitle = Some("Select a plugin to view details.".to_string());
            params.is_searchable = true;
            params.auto_number_shortcuts = false;
            params.search_placeholder = Some("Type to search plugins".to_string());
            params.items = plugins
                .iter()
                .map(|plugin| {
                    let plugin_id = plugin.config_name.clone();
                    SelectionItem {
                        name: plugin.display_name.clone(),
                        description: plugin.description.clone(),
                        search_value: Some(format!(
                            "{} {} {}",
                            plugin.display_name,
                            plugin_id,
                            plugin.description.as_deref().unwrap_or_default()
                        )),
                        actions: vec![Box::new(move |tx| {
                            tx.send(AppEvent::OpenCloudPluginDetail {
                                thread_id,
                                plugin_id: plugin_id.clone(),
                            });
                        })],
                        dismiss_on_select: true,
                        ..Default::default()
                    }
                })
                .collect();
        } else {
            let status = match result {
                Ok(None) => "Loading your ChatGPT plugins…".to_string(),
                Ok(Some(_)) => "No installed ChatGPT plugins are available.".to_string(),
                Err(error) => format!("Could not load your ChatGPT plugins. {error}"),
            };
            params.items.push(SelectionItem {
                name: status,
                is_disabled: true,
                ..Default::default()
            });
        }
        params
    }
}
