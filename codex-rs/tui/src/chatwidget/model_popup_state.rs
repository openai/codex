//! Accept current account-scoped model replies and refresh present pickers without reopening them.
//! Preserve highlighted models by wire slug, independent of their display names.

use super::model_popups::ALL_MODELS_SELECTION_VIEW_ID;
use super::model_popups::MODEL_LOADING_VIEW_ID;
use super::model_popups::MODEL_OPTIONS_VIEW_ID;
use super::model_popups::MODEL_SELECTION_VIEW_ID;
use super::*;

const PERSISTENT_MODEL_VIEW_ID: &str = "persistent-models";

impl ChatWidget {
    pub(super) fn open_persistent_model_picker(&mut self) {
        let (model_ids, items): (Vec<_>, Vec<_>) = self
            .persistent_models()
            .map(|model| {
                let item = SelectionItem {
                    name: model.display_name.clone(),
                    actions: vec![self.select_session_model_action(
                        model.model.clone(),
                        Some(ReasoningEffortConfig::Persistent),
                    )],
                    dismiss_on_select: true,
                    ..Default::default()
                };
                (model.model.clone(), item)
            })
            .unzip();
        if items.is_empty() || self.restrict_model_picker_to_luna_reserve() {
            if self
                .bottom_pane
                .dismiss_view_by_id(PERSISTENT_MODEL_VIEW_ID)
            {
                self.on_modal_or_popup_closed();
            }
            return;
        }
        self.show_model_selection_view(
            model_ids,
            SelectionViewParams {
                view_id: Some(PERSISTENT_MODEL_VIEW_ID),
                header: self.model_menu_header("Select a Model for Persistent Mode", ""),
                items,
                ..SelectionViewParams::picker()
            },
        );
    }

    pub(crate) fn model_picker_unavailable(&self) -> Option<String> {
        match self.model_catalog.provider_write.try_lock() {
            Ok(change) => change
                .blocks_models(self.model_catalog.provider())
                .then(|| crate::app::provider::MODEL_LIST_RESTART_HINT.into()),
            Err(_) => {
                Some("Saving the default provider. Try /model after the save finishes.".into())
            }
        }
    }

    pub(super) fn scope_model_picker_event(&self) -> impl Fn(AppEvent) -> AppEvent + use<> {
        let backend = self.model_catalog.backend;
        let provider_revision = self.model_catalog.provider_revision();
        let thread_id = self.thread_id;
        move |event| match backend {
            Some(backend) => AppEvent::ScopedModelPicker {
                backend,
                provider_revision,
                thread_id,
                event: Box::new(event),
            },
            None => event,
        }
    }

    pub(crate) fn dismiss_stale_model_picker(&mut self) {
        self.model_popup_request_id = None;
        self.daybreak_refresh_pending = false;
        if let Some((fork_id, prompt)) = self.pending_safety_rewrite.take()
            && self.thread_id == Some(fork_id)
        {
            self.restore_user_message_to_composer(prompt.into());
        }
        if self.cloud_picker_selection.take().is_some() {
            self.sync_model_commands();
        }
        let had_popup = !self.no_modal_or_popup_active();
        for id in [
            PERSISTENT_MODEL_VIEW_ID,
            MODEL_LOADING_VIEW_ID,
            MODEL_OPTIONS_VIEW_ID,
            ALL_MODELS_SELECTION_VIEW_ID,
            MODEL_SELECTION_VIEW_ID,
        ] {
            while self.bottom_pane.dismiss_view_by_id(id) {}
        }
        if had_popup && self.no_modal_or_popup_active() {
            self.app_event_tx.send(AppEvent::SettingsSelectionClosed);
        }
    }

    pub(super) fn set_model_provider(&mut self, provider: &str) {
        if self.config.model_provider_id != provider {
            // A menu or reset request from the previous provider may no longer apply.
            self.clear_pending_rate_limit_reset_requests();
            self.config.model_provider_id = provider.to_owned();
        }
        self.sync_usage_command_enabled();
        self.select_thread_catalog();
    }

    fn select_thread_catalog(&mut self) {
        if self.thread_params_mode == crate::ThreadParamsMode::Cloud
            || self.model_catalog.provider().is_none()
            || (self.model_catalog.provider() == Some(self.config.model_provider_id.as_str())
                && self.model_catalog.snapshot_is_current())
        {
            return;
        }
        self.dismiss_stale_model_picker();
        Arc::make_mut(&mut self.model_catalog)
            .select_provider(self.config.model_provider_id.clone());
        // API-key access metadata is scoped to the thread and working directory.
        if self.model_catalog.models().is_empty() || self.daybreak_uses_api_key_auth() {
            self.refresh_account_scoped_models();
        } else {
            self.app_event_tx.send(AppEvent::SyncModelCatalog);
        }
    }

    pub(crate) fn refresh_retained_model_catalog(&mut self, catalog: Arc<ModelCatalog>) {
        let was_paused = self.paused_daybreak_model().is_some();
        // Cloud and older servers have a single unscoped catalog. Adopt its latest
        // snapshot here because select_thread_catalog only handles named providers.
        if self.model_catalog.provider() == catalog.provider()
            || !self.model_catalog.shares_cache(&catalog)
        {
            self.model_catalog = catalog;
        }
        self.select_thread_catalog();
        self.set_daybreak_enabled(self.daybreak_enabled);
        self.notify_daybreak_change(was_paused);
        self.refresh_effective_service_tier();
        self.refresh_model_dependent_surfaces();
    }

    pub(crate) fn cancel_provider_model_requests(&mut self, id: &str) {
        if self.model_catalog.affected_by_provider_edit(id) {
            self.finish_daybreak_refresh();
            self.dismiss_stale_model_picker();
            self.sync_model_commands();
        }
    }

    pub(crate) fn clear_account_models(&mut self, except_provider: Option<&str>) {
        Arc::make_mut(&mut self.model_catalog).clear_models(except_provider);
        self.sync_model_commands();
    }

    pub(crate) fn refresh_account_scoped_models(&mut self) {
        if self.model_catalog.provider_may_have_changed() {
            return;
        }
        if self.daybreak_uses_api_key_auth() {
            self.daybreak_refresh_pending = self.daybreak_account_eligible();
            for model in Arc::make_mut(&mut self.model_catalog).models_mut() {
                model.available_access_programs = None;
            }
        }
        let request_id = uuid::Uuid::new_v4();
        self.model_popup_request_id = Some(request_id);
        self.app_event_tx.send(AppEvent::FetchModels { request_id });
    }

    fn model_popup_view_id(&self) -> Option<&'static str> {
        [
            MODEL_SELECTION_VIEW_ID,
            ALL_MODELS_SELECTION_VIEW_ID,
            PERSISTENT_MODEL_VIEW_ID,
        ]
        .into_iter()
        .find(|view_id| {
            self.bottom_pane
                .selected_index_for_present_view(view_id)
                .is_some()
        })
    }

    pub(crate) fn model_popup_request_is_current(&self, request_id: uuid::Uuid) -> bool {
        self.model_popup_request_id == Some(request_id)
    }

    pub(crate) fn on_models_loaded(
        &mut self,
        request_id: uuid::Uuid,
        result: Result<Vec<ModelPreset>, String>,
    ) -> bool {
        if !self.model_popup_request_is_current(request_id) {
            return false;
        }
        self.model_popup_request_id = None;
        let updated =
            !self.model_catalog.provider_may_have_changed() && self.apply_model_list(result);
        // A failed or empty discovery keeps automatic treatment. Only the current
        // request can release input, after its forwarding policy has been applied.
        self.finish_daybreak_refresh();
        updated
    }

    pub(crate) fn finish_daybreak_refresh(&mut self) {
        if std::mem::take(&mut self.daybreak_refresh_pending)
            && self.pending_safety_rewrite.is_none()
        {
            self.submit_initial_user_message_if_pending();
            self.maybe_send_next_queued_input();
        }
    }

    fn apply_model_list(&mut self, result: Result<Vec<ModelPreset>, String>) -> bool {
        let loading = self.bottom_pane.active_view_id() == Some(MODEL_LOADING_VIEW_ID);
        self.bottom_pane.dismiss_view_by_id(MODEL_LOADING_VIEW_ID);
        if loading {
            match &result {
                Ok(presets) => self.open_model_popup_with_presets(presets.clone()),
                Err(_) => self.add_error_message("Could not load models. Try /model again.".into()),
            }
            if self.no_modal_or_popup_active() {
                self.on_modal_or_popup_closed();
            }
        }
        let Ok(presets) = result else {
            return false;
        };
        // A successful routing refresh supersedes the temporary list, even when
        // there are no models. Ordinary picker discovery keeps its existing fallback.
        if !self.model_catalog.retained_for_routing
            && (presets.is_empty() || self.model_catalog.models() == presets)
        {
            return false;
        }
        let was_paused = self.paused_daybreak_model().is_some();
        if self.daybreak_uses_api_key_auth() {
            Arc::make_mut(&mut self.model_catalog).set_scoped_models(presets);
        } else {
            Arc::make_mut(&mut self.model_catalog).set_models(presets);
        }
        self.set_daybreak_enabled(self.daybreak_enabled);
        self.notify_daybreak_change(was_paused);
        self.refresh_effective_service_tier();
        self.refresh_model_dependent_surfaces();
        true
    }

    /// Keep a present model picker aligned with the active task, including Reserve entry/exit.
    pub(super) fn refresh_open_model_picker(&mut self) {
        // Refresh an existing parent without reopening it or interrupting its reasoning child.
        match self.model_popup_view_id() {
            Some(MODEL_SELECTION_VIEW_ID) => self.open_model_popup_with_presets(
                self.model_catalog.try_list_models().unwrap_or_default(),
            ),
            Some(PERSISTENT_MODEL_VIEW_ID) => self.open_persistent_model_picker(),
            Some(ALL_MODELS_SELECTION_VIEW_ID) => self.open_all_models_popup(),
            _ => {}
        }
    }

    pub(super) fn show_model_selection_view(
        &mut self,
        model_ids: Vec<String>,
        mut params: SelectionViewParams,
    ) {
        let selected_index = params
            .view_id
            .and_then(|view_id| self.bottom_pane.selected_index_for_present_view(view_id));
        let selected_model = selected_index.and_then(|index| self.model_popup_model_ids.get(index));
        params.initial_selected_idx = model_ids
            .iter()
            .position(|model| Some(model) == selected_model);
        self.model_popup_model_ids = model_ids;
        if let Some(view_id) = params.view_id.filter(|_| selected_index.is_some()) {
            self.bottom_pane
                .replace_selection_view_if_present(view_id, params);
        } else {
            self.bottom_pane.show_selection_view(params);
        }
    }
}
