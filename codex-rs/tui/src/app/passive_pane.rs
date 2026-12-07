//! A conversation's transcript can belong to a live widget or a captured sidebar display.

use super::SideCompanion;
use super::thread_views::ThreadView;
use crate::history_cell::HistoryCell;
use crate::transcript_view::TranscriptView;
use std::sync::Arc;

pub(super) enum PassivePane<'a> {
    Resident(&'a mut ThreadView),
    Captured(&'a mut SideCompanion),
}

impl PassivePane<'_> {
    pub(super) fn transcript(&mut self) -> (&mut TranscriptView, &mut Vec<Arc<dyn HistoryCell>>) {
        match self {
            Self::Resident(view) => (&mut view.transcript_view, &mut view.transcript_cells),
            Self::Captured(pane) => (&mut pane.view, &mut pane.cells),
        }
    }
}
