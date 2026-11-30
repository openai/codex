//! Navigate logical fields while paging through their wrapped screen lines.

use crate::bottom_pane::ScrollState;
use crate::keymap::ListAction;
use crate::status::StatusFieldId;
use crate::status::StatusTab;
use std::ops::Range;

#[derive(Default)]
pub(super) struct Viewport {
    selected: Option<StatusFieldId>,
    pub(super) offset: usize,
    pub(super) height: usize,
}

impl Viewport {
    pub(super) fn reset(&mut self) {
        self.selected = None;
        self.offset = 0;
    }

    /// Resolve the selection against the latest quota/billing data and terminal width.
    pub(super) fn reconcile(&mut self, tab: &StatusTab) -> Option<usize> {
        self.offset = self.offset.min(tab.lines.len().saturating_sub(self.height));
        let selected = self.selected.as_ref()?;
        let Some(index) = tab
            .fields
            .iter()
            .position(|(_, field)| &field.id == selected)
        else {
            self.selected = None;
            return None;
        };
        let range = &tab.fields[index].0;
        if !self.intersects(range) {
            self.reveal(range);
        }
        Some(index)
    }

    fn intersects(&self, range: &Range<usize>) -> bool {
        range.end > self.offset && range.start < self.offset + self.height.max(1)
    }

    fn reveal(&mut self, range: &Range<usize>) {
        if range.start < self.offset || range.len() > self.height {
            self.offset = range.start;
        } else {
            self.offset = self.offset.max(range.end.saturating_sub(self.height));
        }
    }

    pub(super) fn navigate(&mut self, tab: &StatusTab, action: ListAction) {
        let selected_idx = self.reconcile(tab);
        let max_offset = tab.lines.len().saturating_sub(self.height);
        if matches!(action, ListAction::PageDown | ListAction::PageUp) {
            let step = self.height.max(1);
            self.offset = if action == ListAction::PageDown {
                (self.offset + step).min(max_offset)
            } else {
                self.offset.saturating_sub(step)
            };
            if selected_idx.is_some_and(|idx| !self.intersects(&tab.fields[idx].0)) {
                self.selected = None;
            }
            return;
        }

        let mut state = ScrollState {
            selected_idx,
            ..Default::default()
        };
        let movement = if action == ListAction::MoveUp && selected_idx.is_none() {
            ListAction::JumpBottom
        } else {
            action
        };
        state.apply_vertical_action(movement, tab.fields.len(), self.height);
        if let Some(index) = state.selected_idx {
            let (range, field) = &tab.fields[index];
            self.selected = Some(field.id.clone());
            self.reveal(range);
            if action == ListAction::JumpBottom {
                self.offset = max_offset;
            }
        }
    }
}
