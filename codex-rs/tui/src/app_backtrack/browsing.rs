//! Browsing lifecycle: retain the origin, load earlier prompts, and cancel without rewinding.

use super::*;
use crate::app::thread_views::ThreadView;
use crate::transcript_view::TranscriptBookmark;

pub(super) enum BrowsingOrigin {
    Owned(TranscriptBookmark),
    Overlay(TranscriptBookmark),
    Inline,
}

impl ThreadView {
    pub(crate) fn update_backtrack_selection(
        &mut self,
        nth_user_message: usize,
        mut overlay: Option<&mut Overlay>,
    ) {
        if let Some(cell_idx) = nth_user_position(&self.transcript_cells, nth_user_message) {
            self.backtrack.nth_user_message = nth_user_message;
            if let Some(Overlay::Transcript(t)) = overlay.as_deref_mut() {
                t.set_highlight_cell(Some(cell_idx));
            }
            if overlay.is_none() {
                self.transcript_view.set_highlight(Some(cell_idx));
                self.transcript_view
                    .ensure_entry_visible(&self.transcript_cells, cell_idx);
            }
        } else {
            self.backtrack.nth_user_message = usize::MAX;
            if let Some(Overlay::Transcript(t)) = overlay {
                t.set_highlight_cell(/*cell*/ None);
            }
            self.transcript_view.set_highlight(/*index*/ None);
        }
    }

    pub(crate) fn reset_backtrack_state(&mut self) {
        self.backtrack.origin = None;
        self.backtrack.primed = false;
        self.backtrack.overlay_preview_active = false;
        self.backtrack.base_id = None;
        self.backtrack.nth_user_message = usize::MAX;
        self.transcript_view.set_highlight(/*index*/ None);
        self.chat_widget.clear_esc_backtrack_hint();
    }

    /// Restore the saved position. Returns whether browsing opened the overlay.
    pub(crate) fn cancel_browsing(&mut self, overlay: Option<&mut Overlay>) -> bool {
        let origin = self.backtrack.origin.take();
        self.reset_backtrack_state();
        match origin {
            Some(BrowsingOrigin::Owned(bookmark)) => {
                self.transcript_view.restore_bookmark(bookmark)
            }
            Some(BrowsingOrigin::Overlay(bookmark)) => {
                if let Some(Overlay::Transcript(overlay)) = overlay {
                    overlay.restore_bookmark(bookmark);
                }
            }
            Some(BrowsingOrigin::Inline) => return true,
            None => {}
        }
        false
    }
}

impl App {
    /// A page can start inside an answer, leaving its oldest prompt far from the viewport edge.
    pub(crate) fn browsing_needs_history(&self) -> bool {
        self.backtrack.overlay_preview_active
            && matches!(self.backtrack.nth_user_message, 0 | usize::MAX)
            && match &self.overlay {
                Some(Overlay::Transcript(overlay)) => !overlay.has_active_interaction(),
                _ => !self.transcript_view.has_active_interaction(),
            }
    }

    pub(crate) fn cancel_primed_browsing_for_event(&mut self, event: &TuiEvent) {
        let interrupts_escape_pair = match event {
            TuiEvent::Key(key) => key.code != KeyCode::Esc && key.kind != KeyEventKind::Release,
            TuiEvent::Mouse(mouse) => mouse.kind != crossterm::event::MouseEventKind::Moved,
            TuiEvent::Paste(text) => !text.is_empty(),
            TuiEvent::Draw
            | TuiEvent::Resume
            | TuiEvent::Resize(_)
            | TuiEvent::FocusGained
            | TuiEvent::FocusLost => false,
        };
        if self.backtrack.primed
            && !self.backtrack.overlay_preview_active
            && self.backtrack.nth_user_message == usize::MAX
            && interrupts_escape_pair
        {
            self.reset_backtrack_state();
        }
    }

    pub(super) fn remember_browsing_origin(&mut self, tui: &tui::Tui) {
        if self.backtrack.origin.is_some() {
            return;
        }
        self.backtrack.origin = Some(match &mut self.overlay {
            Some(Overlay::Transcript(overlay)) => BrowsingOrigin::Overlay(overlay.bookmark()),
            _ if tui.is_owned_screen() => BrowsingOrigin::Owned(self.transcript_bookmark()),
            _ => BrowsingOrigin::Inline,
        });
    }

    pub(crate) fn cancel_transcript_browsing(&mut self, tui: &mut tui::Tui) {
        if self
            .thread_views
            .current_mut()
            .cancel_browsing(self.overlay.as_mut())
        {
            self.close_transcript_overlay(tui);
        }
        tui.frame_requester().schedule_frame();
    }

    pub(super) fn set_browsing_details(&mut self, detailed: bool) {
        let mode = self.chat_widget.history_render_mode();
        if let Some(Overlay::Transcript(overlay)) = &mut self.overlay {
            overlay.set_presentation(detailed, mode);
        } else {
            self.transcript_view.set_presentation(detailed, mode);
            if let Some(index) =
                nth_user_position(&self.transcript_cells, self.backtrack.nth_user_message)
            {
                self.jump_to_transcript_entry(index);
            }
        }
        self.apply_backtrack_selection_internal(self.backtrack.nth_user_message);
    }

    pub(super) fn browsing_details(&self) -> bool {
        match &self.overlay {
            Some(Overlay::Transcript(overlay)) => overlay.is_detailed(),
            _ => self.transcript_view.is_detailed(),
        }
    }
}
