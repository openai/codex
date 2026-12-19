//! Apply a page to its conversation, including when the user has moved to another pane.

use super::*;
use crate::history_cell::UserHistoryCell;
use crate::history_cell::is_session_history_prefix_cell;
use std::ops::Range;

impl App {
    /// A page can outlive its owner. Only the displayed owner shares the terminal overlay.
    pub(in crate::app) fn history_page_target(
        &mut self,
        thread_id: ThreadId,
    ) -> Option<(&mut ThreadView, Option<&mut Overlay>)> {
        let key = self.thread_view_key(thread_id);
        let shown = self.thread_views.current_key() == Some(key);
        let view = self
            .thread_views
            .get_including_voice_mut(key, &mut self.background_voice)?;
        Some((view, self.overlay.as_mut().filter(|_| shown)))
    }

    /// Remove prompts revealed as internal review input by an older page's review marker.
    pub(super) fn remove_hidden_review_cells(
        &mut self,
        tui: &mut tui::Tui,
        turns: &[Turn],
        hidden_item_ids: &HashSet<(&str, &str)>,
        thread_id: ThreadId,
        cwd: &std::path::Path,
        visibility: RawReasoningVisibility,
    ) {
        if hidden_item_ids.is_empty() {
            return;
        }
        let user_items = turns
            .iter()
            .flat_map(|turn| {
                turn.item_payloads()
                    .map(move |item| (turn.id.as_str(), item))
            })
            .filter(|(_, item)| matches!(item, ThreadItemPayload::UserMessage { .. }))
            .map(|(turn_id, item)| (hidden_item_ids.contains(&(turn_id, item.id())), item))
            .collect::<Vec<_>>();
        let projected_user_cells = thread_items_to_transcript_cells(
            Some(thread_id),
            cwd,
            user_items.iter().map(|(_, item)| (*item).clone()),
            visibility,
            Some(&self.config),
        );
        let persisted_user_cells = user_items
            .into_iter()
            .zip(projected_user_cells)
            .map(|((hidden, _), cell)| (hidden, cell))
            .collect();
        if let Some((target, overlay)) = self.history_page_target(thread_id)
            && target.remove_hidden_prompts(overlay, persisted_user_cells)
            && self.current_displayed_thread_id() == Some(thread_id)
        {
            self.close_transcript_overlay(tui);
        }
    }
}

impl ThreadView {
    /// Returns the prepended range and whether the inline backtrack overlay should close.
    pub(super) fn insert_older_page(
        &mut self,
        mut overlay: Option<&mut Overlay>,
        cells: TranscriptCells,
        split_images: TranscriptCells,
        split_insertion: Option<usize>,
        turns: &[Turn],
        has_older: bool,
    ) -> (Range<usize>, bool) {
        let images = split_insertion.and_then(|index| {
            if split_images.is_empty() {
                return None;
            }
            let inserted = index..index + split_images.len();
            if let Some(Overlay::Transcript(overlay)) = overlay.as_deref_mut() {
                overlay.insert_history_page(index, split_images.clone());
            }
            self.transcript_cells.splice(index..index, split_images);
            Some(inserted)
        });
        let inserted = self.prepend_older_transcript_cells(cells, overlay.as_deref_mut());
        self.transcript_view
            .history_page_loaded(&self.transcript_cells, inserted.clone(), images);
        if !inserted.is_empty() {
            self.join_older_activity_group(inserted.end, turns, overlay.as_deref_mut());
        }
        self.scrollback_has_older_history = has_older;
        if self.backtrack.overlay_preview_active
            && self.backtrack.nth_user_message == usize::MAX
            && !has_older
        {
            let close_overlay = self.cancel_browsing(overlay);
            self.chat_widget.add_info_message(
                "No previous message to edit.".to_string(),
                /*hint*/ None,
            );
            return (inserted, close_overlay);
        }
        if self.backtrack.overlay_preview_active {
            self.update_backtrack_selection(self.backtrack.nth_user_message, overlay);
            // Keep the prompt Enter will edit visible when the last page settles.
            if !has_older && !self.transcript_view.is_select_mode() {
                self.transcript_view.cancel_beginning();
            }
        }
        (inserted, false)
    }

    /// Returns whether removing a prompt canceled an inline backtrack overlay.
    fn remove_hidden_prompts(
        &mut self,
        mut overlay: Option<&mut Overlay>,
        persisted_user_cells: Vec<(bool, Arc<dyn HistoryCell>)>,
    ) -> bool {
        let indices = hidden_transcript_indices(&self.transcript_cells, persisted_user_cells);
        if indices.is_empty() {
            return false;
        }
        let mut close_overlay = false;
        if self.backtrack.overlay_preview_active {
            let selected_index = crate::app_backtrack::nth_user_position(
                &self.transcript_cells,
                self.backtrack.nth_user_message,
            );
            if selected_index.is_some_and(|selected| indices.contains(&selected)) {
                close_overlay = self.cancel_browsing(overlay.as_deref_mut());
            } else {
                let removed_visible_users = indices
                    .iter()
                    .filter(|&&index| {
                        selected_index.is_some_and(|selected| index < selected)
                            && crate::app_backtrack::user_count(std::slice::from_ref(
                                &self.transcript_cells[index],
                            )) != 0
                    })
                    .count();
                self.backtrack.nth_user_message = self
                    .backtrack
                    .nth_user_message
                    .saturating_sub(removed_visible_users);
            }
        }
        // A paused revision received the same older pages, but not newer prompts.
        let current = &self.transcript_cells;
        let hidden = |cells: &[Arc<dyn HistoryCell>]| {
            let user = |cell: &Arc<dyn HistoryCell>| cell.as_any().is::<UserHistoryCell>();
            let prompts = current
                .iter()
                .enumerate()
                .filter(|(_, cell)| user(cell))
                .take(cells.iter().filter(|c| user(c)).count())
                .map(|(i, cell)| (indices.contains(&i), Arc::clone(cell)))
                .collect();
            hidden_transcript_indices(cells, prompts)
        };
        self.transcript_view.hide_prompts(current, &indices, hidden);
        for index in indices {
            self.transcript_cells.remove(index);
        }
        self.retain_native_history();
        self.transcript_view.restart_search();
        self.transcript_view
            .history_loaded(&self.transcript_cells, 0..0);
        if let Some(Overlay::Transcript(overlay)) = overlay {
            overlay.replace_cells(self.transcript_cells.clone());
        }
        close_overlay
    }

    /// Insert each page once, keeping session headers and any backtrack selection in place.
    pub(in crate::app) fn prepend_older_transcript_cells(
        &mut self,
        cells: Vec<Arc<dyn HistoryCell>>,
        overlay: Option<&mut Overlay>,
    ) -> Range<usize> {
        if self.backtrack.overlay_preview_active {
            let added_prompts = crate::app_backtrack::user_count(&cells);
            self.backtrack.nth_user_message = if self.backtrack.nth_user_message == usize::MAX {
                added_prompts.checked_sub(1).unwrap_or(usize::MAX)
            } else {
                self.backtrack
                    .nth_user_message
                    .saturating_add(added_prompts)
            };
        }
        let index = if let Some(Overlay::Transcript(overlay)) = overlay {
            overlay.prepend(cells.clone())
        } else {
            history_prefix_len(&self.transcript_cells)
        };
        let inserted = index..index + cells.len();
        self.transcript_cells.splice(index..index, cells);
        inserted
    }
}

fn history_prefix_len(cells: &[Arc<dyn HistoryCell>]) -> usize {
    cells
        .iter()
        .rposition(|cell| is_session_history_prefix_cell(cell.as_ref()))
        .map_or(/*default*/ 0, |index| index + 1)
}

/// Match repeated user messages from newest to oldest so identical visible prompts stay distinct.
pub(super) fn hidden_transcript_indices(
    cells: &[Arc<dyn HistoryCell>],
    mut persisted_user_cells: Vec<(bool, Arc<dyn HistoryCell>)>,
) -> Vec<usize> {
    let mut indices = Vec::new();
    for (index, cell) in cells.iter().enumerate().rev() {
        let Some(user_cell) = cell.as_any().downcast_ref::<UserHistoryCell>() else {
            continue;
        };
        let Some(position) = persisted_user_cells.iter().rposition(|(_, projected)| {
            projected
                .as_any()
                .downcast_ref::<UserHistoryCell>()
                .is_some_and(|projected| {
                    projected.message == user_cell.message
                        && projected.text_elements == user_cell.text_elements
                        && projected.local_image_paths == user_cell.local_image_paths
                        && projected.remote_image_urls == user_cell.remote_image_urls
                })
        }) else {
            continue;
        };
        if persisted_user_cells[position].0 {
            indices.push(index);
        }
        persisted_user_cells.truncate(position);
    }
    indices
}
