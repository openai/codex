//! Expose live activity identity and local detail rendering to the owned transcript.
//! Canonical cells retain all available data; presentation does not modify tool execution.

use super::*;
use crate::transcript_view::ActivityTranscriptLines;

impl ChatWidget {
    pub(crate) fn active_activity_cell(&self) -> Option<&dyn HistoryCell> {
        self.transcript.active_cell.as_deref()
    }

    /// Render only the chosen activity presentation, before any auxiliary live text.
    pub(crate) fn active_cell_owned_transcript_lines(
        &self,
        width: u16,
        expanded: bool,
    ) -> Option<ActivityTranscriptLines> {
        ActivityTranscriptLines::from_cell(
            self.active_activity_cell(),
            self.history_render_mode(),
            width,
            expanded,
            self.active_auxiliary_lines(width),
        )
    }

    pub(crate) fn active_auxiliary_lines(&self, width: u16) -> Vec<HyperlinkLine> {
        let active = self.active_activity_cell();
        let mode = self.history_render_mode();
        self.active_cell_hyperlink_lines_with(width, |cell, width| {
            if active.is_some_and(|active| std::ptr::eq(active, cell)) {
                Vec::new()
            } else {
                history_cell::fullscreen_session_lines(cell, width, /*detailed*/ false, mode)
            }
        })
        .unwrap_or_default()
    }
}
