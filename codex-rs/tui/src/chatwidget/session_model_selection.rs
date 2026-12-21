//! Session-only model selections leave durable defaults untouched. Explicit Astra selections retain
//! their originating task and are checked against its effective model when the app applies them.

use super::*;
use crate::bottom_pane::SelectionSecondaryAction;
use crate::keymap::ListAction;
use crate::model_catalog::LUNA_RESERVE_MODEL;

pub(super) enum PickerScope {
    Default,
    Session,
    PlanPrompt,
}

/// A final Astra selection whose model transition must be checked while the app applies it.
#[derive(Debug)]
pub(crate) enum AstraModelPickerAction {
    UpdateModel,
    ApplyModelSelection {
        effort: Option<ReasoningEffortConfig>,
    },
    ApplyAdvancedReasoning {
        effort: ReasoningEffortConfig,
    },
    SelectSessionModel {
        effort: Option<ReasoningEffortConfig>,
        service_tier: Option<String>,
    },
}

impl AstraModelPickerAction {
    pub(super) fn into_picker_event(self, thread_id: Option<ThreadId>, model: String) -> AppEvent {
        match thread_id {
            Some(thread_id) => AppEvent::AstraSelectedFromModelPicker {
                thread_id,
                model,
                action: self,
            },
            None => self.into_app_event(model),
        }
    }

    pub(crate) fn into_app_event(self, model: String) -> AppEvent {
        match self {
            Self::UpdateModel => AppEvent::UpdateModel(model),
            Self::ApplyModelSelection { effort } => AppEvent::ApplyModelSelection { model, effort },
            Self::ApplyAdvancedReasoning { effort } => {
                AppEvent::ApplyAdvancedReasoning { model, effort }
            }
            Self::SelectSessionModel {
                effort,
                service_tier,
            } => AppEvent::SelectSessionModel {
                model,
                effort,
                service_tier,
            },
        }
    }
}

impl ChatWidget {
    pub(super) fn provider_requires_session_selection(&self) -> bool {
        !self.model_catalog.is_default_provider()
            || self.model_catalog.source_changed(&self.config)
            || (self.model_catalog.provider().is_none()
                && self.thread_params_mode != crate::ThreadParamsMode::Cloud)
    }

    pub(super) fn picker_scope(
        &self,
        model: &str,
        effort: Option<&ReasoningEffortConfig>,
    ) -> PickerScope {
        if self.provider_requires_session_selection() {
            return PickerScope::Session;
        }
        if self.thread_params_mode != crate::ThreadParamsMode::Cloud
            && effort != Some(&ReasoningEffortConfig::Ultra)
            && self.should_prompt_plan_mode_reasoning_scope(model, effort.cloned())
        {
            return PickerScope::PlanPrompt;
        }
        // Like Desktop, an effort edit on an existing thread leaves the default alone.
        let started =
            self.turn_lifecycle.has_turn_history || self.turn_lifecycle.is_running_or_admitted();
        if started && self.selected_model_and_effort().0 == model {
            PickerScope::Session
        } else {
            PickerScope::Default
        }
    }

    pub(super) fn session_model_shortcut(
        &self,
        model: String,
        effort: Option<ReasoningEffortConfig>,
    ) -> Option<SelectionSecondaryAction> {
        // Reserve selections are already session-only.
        if model == LUNA_RESERVE_MODEL {
            return None;
        }
        let key = key_hint::plain(KeyCode::Char('s'));
        let keymap = self.bottom_pane.list_keymap();
        let scope = self.picker_scope(&model, effort.as_ref());
        let mut hints = Vec::new();
        if let Some(accept) = keymap.primary_hint(ListAction::Accept) {
            let label = match scope {
                PickerScope::Session => " session",
                PickerScope::PlanPrompt => " scope · ",
                PickerScope::Default if effort == Some(ReasoningEffortConfig::Ultra) => " apply · ",
                PickerScope::Default => " default · ",
            };
            hints.extend([accept.into(), label.dim()]);
        }
        if !matches!(scope, PickerScope::Session) || hints.is_empty() {
            hints.extend([key.into(), " session".dim()]);
        }
        if let Some(cancel) = keymap.primary_hint(ListAction::Cancel) {
            hints.extend([" · ".dim(), cancel.into(), " back".dim()]);
        }
        Some(SelectionSecondaryAction {
            key,
            footer_hint: hints.into(),
            action: self.select_session_model_action(model, effort),
        })
    }

    pub(super) fn select_session_model_action(
        &self,
        model: String,
        effort: Option<ReasoningEffortConfig>,
    ) -> SelectionAction {
        let warning = effort
            .as_ref()
            .and_then(|effort| self.ultra_reasoning_concurrency_warning(effort));
        let sparkle_thread = self.sparkle_thread_for_picker_action(&model);
        let scoped = self.scope_model_picker_event();
        Box::new(move |tx| {
            tx.send(scoped(
                AstraModelPickerAction::SelectSessionModel {
                    effort: effort.clone(),
                    service_tier: None,
                }
                .into_picker_event(sparkle_thread, model.clone()),
            ));
            if let Some(warning) = warning.clone() {
                tx.send(scoped(AppEvent::InsertHistoryCell(Box::new(
                    history_cell::new_warning_event(warning),
                ))));
            }
        })
    }
}
