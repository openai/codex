//! Section and page navigation share the rendered row layout, including group headings.
//! Navigation clamps at either end of the visible list.

use super::*;
use crossterm::event::MouseEvent;
use ratatui::layout::Position;
use std::ops::Range;

// The list leaves one column of padding at its right edge.
pub(super) const STATUS_COLUMNS_MIN_WIDTH: u16 = 57;

pub(super) enum TaskListRow {
    Archived,
    Group(usize),
    Task(usize),
    Context(usize),
    Gap,
    ShowMore,
    Dot(usize),
    DotNotice(&'static str),
}

pub(in crate::app::agents_overview_view) enum SectionDirection {
    Next,
    Previous,
}

impl TaskListRow {
    pub(super) fn selection_index(&self) -> Option<usize> {
        match self {
            Self::Task(index) => Some(*index),
            Self::Dot(index) => Some(*index),
            Self::DotNotice(_) => None,
            Self::ShowMore => Some(usize::MAX),
            Self::Archived | Self::Group(_) | Self::Context(_) | Self::Gap => None,
        }
    }
}

pub(super) fn visible_page(
    entries: &[TaskListRow],
    selected_index: usize,
    state: &mut AgentsOverviewViewState,
) -> (usize, Range<usize>) {
    let selected = entries
        .iter()
        .position(|row| row.selection_index() == Some(selected_index))
        .unwrap_or_default();
    let height = usize::from(state.scroll_area.height).max(1);
    let limit = entries.len().saturating_sub(height);
    let mut start = state.scroll.min(limit);
    if state.wheel_scrolled {
        // Start a wheel page at a heading or title. A detail needs its title above it.
        while matches!(
            entries.get(start),
            Some(TaskListRow::Context(_) | TaskListRow::Gap)
        ) {
            start += 1;
        }
        state.scroll = start.min(limit);
        return (selected, start..(start + height).min(entries.len()));
    }
    if selected <= start {
        start = selected;
        if height > 1
            && selected > 0
            && matches!(
                entries[selected - 1],
                TaskListRow::Group(_) | TaskListRow::Archived
            )
        {
            start -= 1;
            if height > 2 && start > 0 && matches!(entries[start - 1], TaskListRow::Archived) {
                start -= 1;
            }
        }
    }
    let context = height > 1 && matches!(entries.get(selected + 1), Some(TaskListRow::Context(_)));
    start = start.max((selected + 1 + usize::from(context)).saturating_sub(height));
    state.scroll = start;
    (selected, start..(start + height).min(entries.len()))
}

impl AgentsOverviewView {
    pub(super) fn center_rows(
        &self,
        indices: &[usize],
        state: &AgentsOverviewViewState,
    ) -> Vec<TaskListRow> {
        let mut rows = self.grouped_rows(indices, state);
        // A heading or separator would occupy the only line and hide the task.
        if state.scroll_area.height == 1 {
            rows.retain(|row| {
                !matches!(
                    row,
                    TaskListRow::Archived | TaskListRow::Group(_) | TaskListRow::Gap
                )
            });
        } else if state.scroll_area.height == 2
            && let Some(start) = rows
                .iter()
                .position(|row| matches!(row, TaskListRow::Archived))
        {
            // Keep the archive heading and its first task together.
            rows.remove(start + 1);
        }
        rows
    }

    fn grouped_rows(&self, indices: &[usize], state: &AgentsOverviewViewState) -> Vec<TaskListRow> {
        let mut entries = Vec::new();
        if state.status_filter == 0
            && state.connection_notice.is_none()
            && let Some(notice) = self.dot_notice
        {
            entries.push(TaskListRow::DotNotice(notice));
        }
        let mut previous = None;
        let mut shared_heading = false;
        for index in indices.iter().copied() {
            if index >= self.rows.len() && index != usize::MAX {
                if !shared_heading && self.dot_row(index).is_some_and(|row| row.shared) {
                    entries.push(TaskListRow::Group(index));
                    shared_heading = true;
                }
                entries.push(TaskListRow::Dot(index));
                continue;
            }
            if index == usize::MAX {
                entries.push(TaskListRow::Gap);
                entries.push(TaskListRow::ShowMore);
                continue;
            }
            if previous.is_none_or(|previous| !self.same_group(state.grouping, previous, index)) {
                if !entries.is_empty() {
                    entries.push(TaskListRow::Gap);
                }
                if self.rows[index].archived
                    && previous.is_none_or(|prev| !self.rows[prev].archived)
                {
                    entries.push(TaskListRow::Archived);
                }
                entries.push(TaskListRow::Group(index));
            }
            entries.push(TaskListRow::Task(index));
            if state.list_width < STATUS_COLUMNS_MIN_WIDTH && state.scroll_area.height > 1 {
                entries.push(TaskListRow::Context(index));
            }
            previous = Some(index);
        }
        entries
    }

    pub(in crate::app::agents_overview_view) fn jump_selection(&mut self, action: ListAction) {
        let indices = self.selectable_indices();
        let selected = match action {
            ListAction::JumpTop => indices.first(),
            ListAction::JumpBottom => indices.last(),
            _ => return,
        }
        .copied();
        self.selected = selected.unwrap_or(usize::MAX);
        self.state().show_more_selected = selected == Some(usize::MAX);
    }

    pub(in crate::app::agents_overview_view) fn select_section(
        &mut self,
        direction: SectionDirection,
    ) {
        if self.state().rename_target.is_some() {
            return;
        }
        let indices = self.selectable_indices();
        let entries = self.grouped_rows(&indices, &self.state());
        let mut sections = Vec::new();
        let mut current = None;
        for row in entries {
            match row {
                TaskListRow::Group(index) => sections.push(index),
                TaskListRow::Task(index) if index == self.selected => {
                    current = sections.len().checked_sub(1)
                }
                TaskListRow::ShowMore if self.selected == usize::MAX => {
                    current = Some(sections.len())
                }
                TaskListRow::Task(_)
                | TaskListRow::Archived
                | TaskListRow::Context(_)
                | TaskListRow::Gap
                | TaskListRow::ShowMore => {}
                TaskListRow::Dot(index) => {
                    if sections.is_empty() {
                        sections.push(index);
                    }
                    if index == self.selected {
                        current = sections.len().checked_sub(1);
                    }
                }
                TaskListRow::DotNotice(_) => {}
            }
        }
        let target = current.and_then(|current| match direction {
            SectionDirection::Next => current.checked_add(1),
            SectionDirection::Previous => current.checked_sub(1),
        });
        if let Some(index) = target.and_then(|target| sections.get(target)).copied() {
            self.selected = index;
            self.state().show_more_selected = false;
        }
    }

    pub(in crate::app) fn follow_keyboard_selection(&self) {
        self.state().wheel_scrolled = false;
    }

    pub(in crate::app) fn scroll_mouse(&self, event: MouseEvent) -> bool {
        let mut state = self.state();
        let Some(rows) = crate::bottom_pane::wheel_rows_in(event, state.scroll_area) else {
            return false;
        };
        if state.rename_target.is_some() || state.scroll_limit == 0 {
            return false;
        }
        let top = state.help_top.unwrap_or(state.scroll);
        let next = if state.help_top.is_none() && !state.short_page_starts.is_empty() {
            let mut starts = state.short_page_starts.iter().copied();
            if rows > 0 {
                starts.find(|&start| start > top)
            } else {
                starts.rfind(|&start| start < top)
            }
            .unwrap_or(top)
        } else {
            let step = state.scroll_area.height as isize;
            top.saturating_add_signed(isize::from(rows).clamp(-step, step))
                .min(state.scroll_limit)
        };
        if next == top {
            return false;
        }
        if state.help_top.is_some() {
            state.help_top = Some(next);
        } else {
            state.wheel_scrolled = true;
            state.scroll = next;
        }
        true
    }

    pub(super) fn select_filter(&mut self, filter: usize) {
        let mut state = self.state();
        state.status_filter = filter;
        state.scroll = 0;
        state.wheel_scrolled = false;
        drop(state);
        self.reconcile_command_center_selection();
    }

    pub(in crate::app) fn click_row(&mut self, point: Position) {
        let state = self.state();
        if state.rename_target.is_some()
            || state.help_top.is_some()
            || state.removal.is_some()
            || state.creating_worktree
        {
            return;
        }
        if !state.editing_metadata()
            && let Some(&(filter, _)) = state
                .filter_hits
                .iter()
                .find(|(_, rect)| rect.contains(point))
        {
            drop(state);
            self.select_filter(filter);
            return;
        }
        let target = state
            .row_hits
            .iter()
            .find_map(|(target, rect)| rect.contains(point).then_some(*target));
        drop(state);
        let index = match target {
            Some(RowTarget::Thread(id)) => self
                .visible_indices()
                .into_iter()
                .find(|&index| self.rows[index].thread_id == id),
            Some(RowTarget::ShowMore) => self.state().more_available().then_some(usize::MAX),
            Some(RowTarget::Dot(index)) => {
                self.selectable_indices().contains(&index).then_some(index)
            }
            None => None,
        };
        if let Some(index) = index {
            self.selected = index;
            self.state().show_more_selected = index == usize::MAX;
            if self.state().connection_notice.is_none() {
                self.activate();
            }
        }
    }

    pub(in crate::app::agents_overview_view) fn page_selection(&mut self, action: ListAction) {
        let indices = self.selectable_indices();
        let mut state = self.state();
        if state.rename_target.is_some() || indices.is_empty() {
            return;
        }
        let entries = self.center_rows(&indices, &state);
        let (selected, page) = visible_page(&entries, self.selected, &mut state);
        let page_size = entries[page.clone()]
            .iter()
            .filter_map(TaskListRow::selection_index)
            .count()
            .max(1);
        let next = if action == ListAction::PageDown {
            let end = (page.end + page.len()).min(entries.len());
            // Keep a task's detail row with it when the next page ends at its title.
            let end = end - usize::from(matches!(entries.get(end), Some(TaskListRow::Context(_))));
            entries[selected + 1..end]
                .iter()
                .filter_map(TaskListRow::selection_index)
                .take(page_size)
                .last()
                .or_else(|| entries[end..].iter().find_map(TaskListRow::selection_index))
        } else {
            // Leave one row of overlap in case the destination needs its heading.
            let start = page
                .start
                .saturating_sub(usize::from(state.scroll_area.height.saturating_sub(1)));
            entries[start..selected]
                .iter()
                .rev()
                .filter_map(TaskListRow::selection_index)
                .take(page_size)
                .last()
                .or_else(|| {
                    entries[..start]
                        .iter()
                        .rev()
                        .find_map(TaskListRow::selection_index)
                })
        };
        if let Some(next) = next {
            // A second page key may arrive before we paint this selection.
            visible_page(&entries, next, &mut state);
            state.show_more_selected = next == usize::MAX;
            drop(state);
            self.selected = next;
        }
    }
}
