//! Project personal and shared Dot profiles into the same selection order as tasks.
use super::*;
use crate::dot::OpenOrigin;
use ratatui::style::Color;

#[derive(Clone)]
pub(in crate::app) struct DotRow {
    pub id: String,
    pub name: String,
    pub primary: bool,
    pub shared: bool,
    pub status: &'static str,
    pub color: Color,
    pub created_at: Option<i64>,
    pub updated_at: Option<i64>,
}

impl DotRow {
    pub(super) fn timestamp(&self, sort: HistorySort) -> Option<i64> {
        match sort {
            HistorySort::Created => self.created_at,
            HistorySort::Relevance | HistorySort::Updated => self.updated_at,
        }
    }
}

impl AgentsOverviewView {
    pub(in crate::app) fn set_dot_rows(&mut self, rows: Vec<DotRow>, previous: Option<usize>) {
        self.dot_rows = {
            let mut state = self.state();
            rows.into_iter()
                .map(|row| {
                    let next = DOT_SLOT_START - state.dot_slots.len();
                    let index = *state.dot_slots.entry(row.id.clone()).or_insert(next);
                    (index, row)
                })
                .collect()
        };
        if let Some(index) = previous.filter(|&index| self.dot_row(index).is_some()) {
            self.selected = index;
        }
        self.reconcile_command_center_selection();
    }

    pub(in crate::app::agents_overview_view) fn dot_row(&self, index: usize) -> Option<&DotRow> {
        self.dot_rows
            .iter()
            .find(|(slot, _)| *slot == index)
            .map(|(_, row)| row)
    }

    pub(super) fn dot_indices(&self, query: &str) -> Vec<usize> {
        let (personal, shared): (Vec<_>, Vec<_>) = self
            .dot_rows
            .iter()
            .filter(|(_, row)| row.name.to_lowercase().contains(query))
            .partition(|(_, row)| !row.shared);
        personal
            .into_iter()
            .chain(shared)
            .map(|(index, _)| *index)
            .collect()
    }

    pub(in crate::app::agents_overview_view) fn activate_dot(&mut self) -> bool {
        let Some(row) = self.dot_row(self.selected) else {
            return false;
        };
        let id = row.id.clone();
        let mut state = self.state();
        let origin = if let Some(dock_id) = self.dock_id {
            OpenOrigin::CommandCenter(dock_id)
        } else {
            state.completion = Some(ViewCompletion::Accepted);
            OpenOrigin::Conversation
        };
        state.search.clear();
        state.searching = false;
        state.history = None;
        self.app_event_tx
            .send(AppEvent::Dot(crate::dot::Event::Open(Some(id), origin)));
        true
    }
}
