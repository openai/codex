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
    ) -> Option<(PassivePane<'_>, Option<&mut Overlay>)> {
        if self.current_displayed_thread_id() == Some(thread_id) {
            return Some((
                PassivePane::Resident(self.thread_views.current_mut()),
                self.overlay.as_mut(),
            ));
        }
        let key = self.thread_view_key(thread_id);
        if let Some(view) = self
            .thread_views
            .get_including_voice_mut(key, &mut self.background_voice)
        {
            return Some((PassivePane::Resident(view), None));
        }
        let peer = self.threads.side_companions.get_mut(&thread_id)?;
        Some((PassivePane::Captured(peer), None))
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
        if let Some((mut target, overlay)) = self.history_page_target(thread_id)
            && target.remove_hidden_prompts(overlay, persisted_user_cells)
            && self.current_displayed_thread_id() == Some(thread_id)
        {
            self.close_transcript_overlay(tui);
        }
    }
}

impl PassivePane<'_> {
    pub(super) fn older_completion_cell(
        &mut self,
        turn: &Turn,
    ) -> Option<history_cell::FinalMessageSeparator> {
        match self {
            Self::Resident(thread) => thread
                .chat_widget
                .completion_cell(turn, Some(ReplayKind::ResumeInitialMessages)),
            Self::Captured(pane) => history_cell::FinalMessageSeparator::from_turn_once(
                turn,
                &mut pane.display.rendered_completion_turn_ids,
                /*fallback_elapsed*/ None,
                /*fallback_completed_at*/ None,
            ),
        }
    }

    fn splice_older_cells(&mut self, range: Range<usize>, cells: TranscriptCells) {
        match self {
            Self::Resident(thread) => {
                thread.transcript_cells.splice(range, cells);
            }
            Self::Captured(pane) => pane.splice_older_cells(range, cells),
        }
    }

    /// Returns whether the page exhausted the history needed by an inline backtrack overlay.
    pub(super) fn insert_older_page(
        &mut self,
        mut overlay: Option<&mut Overlay>,
        cells: TranscriptCells,
        split_images: TranscriptCells,
        split_insertion: Option<usize>,
        turns: &[Turn],
        has_older: bool,
    ) -> bool {
        let images = split_insertion.and_then(|index| {
            if split_images.is_empty() {
                return None;
            }
            let inserted = index..index + split_images.len();
            if let Some(Overlay::Transcript(overlay)) = overlay.as_deref_mut() {
                overlay.insert_history_page(index, split_images.clone());
            }
            self.splice_older_cells(index..index, split_images);
            Some(inserted)
        });
        let inserted = self.prepend_older_transcript_cells(cells, overlay.as_deref_mut());
        let (view, cells) = self.transcript();
        view.history_page_loaded(cells, inserted.clone(), images);
        if let Self::Resident(thread) = self {
            if !inserted.is_empty() {
                thread.join_older_activity_group(inserted.end, turns, overlay.as_deref_mut());
            }
            thread.scrollback_has_older_history = has_older;
            if thread.backtrack.overlay_preview_active
                && thread.backtrack.nth_user_message == usize::MAX
                && !has_older
            {
                let close_overlay = thread.cancel_browsing(overlay);
                thread.chat_widget.add_info_message(
                    "No previous message to edit.".to_string(),
                    /*hint*/ None,
                );
                return close_overlay;
            }
            if thread.backtrack.overlay_preview_active {
                thread.update_backtrack_selection(thread.backtrack.nth_user_message, overlay);
                // Keep the prompt Enter will edit visible when the last page settles.
                if !has_older && !thread.transcript_view.is_select_mode() {
                    thread.transcript_view.cancel_beginning();
                }
            }
        }
        false
    }

    /// Returns whether removing a prompt canceled an inline backtrack overlay.
    fn remove_hidden_prompts(
        &mut self,
        mut overlay: Option<&mut Overlay>,
        persisted_user_cells: Vec<(bool, Arc<dyn HistoryCell>)>,
    ) -> bool {
        let indices = hidden_transcript_indices(self.transcript().1, persisted_user_cells);
        if indices.is_empty() {
            return false;
        }
        let mut close_overlay = false;
        if let Self::Resident(thread) = self
            && thread.backtrack.overlay_preview_active
        {
            let selected_index = crate::app_backtrack::nth_user_position(
                &thread.transcript_cells,
                thread.backtrack.nth_user_message,
            );
            if selected_index.is_some_and(|selected| indices.contains(&selected)) {
                close_overlay = thread.cancel_browsing(overlay.as_deref_mut());
            } else {
                let removed_visible_users = indices
                    .iter()
                    .filter(|&&index| {
                        selected_index.is_some_and(|selected| index < selected)
                            && crate::app_backtrack::user_count(std::slice::from_ref(
                                &thread.transcript_cells[index],
                            )) != 0
                    })
                    .count();
                thread.backtrack.nth_user_message = thread
                    .backtrack
                    .nth_user_message
                    .saturating_sub(removed_visible_users);
            }
        }
        for index in indices {
            self.splice_older_cells(index..index + 1, Vec::new());
        }
        if let Self::Resident(thread) = self {
            thread.retain_native_history();
        }
        let (view, cells) = self.transcript();
        view.restart_search();
        view.history_loaded(cells, 0..0);
        if let Some(Overlay::Transcript(overlay)) = overlay {
            overlay.replace_cells(cells.clone());
        }
        close_overlay
    }

    /// Insert each page once, keeping session headers and any backtrack selection in place.
    pub(in crate::app) fn prepend_older_transcript_cells(
        &mut self,
        cells: Vec<Arc<dyn HistoryCell>>,
        overlay: Option<&mut Overlay>,
    ) -> Range<usize> {
        if let Self::Resident(thread) = self
            && thread.backtrack.overlay_preview_active
        {
            let added_prompts = crate::app_backtrack::user_count(&cells);
            thread.backtrack.nth_user_message = if thread.backtrack.nth_user_message == usize::MAX {
                added_prompts.checked_sub(1).unwrap_or(usize::MAX)
            } else {
                thread
                    .backtrack
                    .nth_user_message
                    .saturating_add(added_prompts)
            };
        }
        let index = if let Some(Overlay::Transcript(overlay)) = overlay {
            overlay.prepend(cells.clone())
        } else {
            history_prefix_len(self.transcript().1)
        };
        let inserted = index..index + cells.len();
        self.splice_older_cells(index..index, cells);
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
