//! A yank motion builds a normal mark without moving the caret or scrolling the viewport.
//! The clipboard can then serialize, retry and clear it just like a visual selection.

use super::*;

impl TranscriptView {
    pub(in crate::transcript_view) fn can_yank_lines(&self) -> bool {
        !self.disclosure.keymap.has_single_binding(
            KeyCode::Char('Y').into(),
            crate::keymap::KeymapContextSet::transcript().with_transcript_select(),
        )
    }

    pub(super) fn copy_yank(&mut self, cells: &[Arc<dyn HistoryCell>]) -> ViewAction {
        if let Some(text) = self.selected_text(cells).filter(|text| !text.is_empty()) {
            return ViewAction::Copy(text);
        }
        // A motion on an empty line must leave the caret free for the next operator.
        self.clear_select_mark();
        ViewAction::Changed
    }

    pub(super) fn yank_motion(&mut self, motion: CursorMotion, count: usize) -> Option<ViewAction> {
        let snapshot = self.snapshot_cells()?;
        let cells = snapshot.as_ref();
        let cursor = self.selection.as_ref()?.end;
        if matches!(motion, CursorMotion::Beginning)
            && !self.has_dot_focus()
            && self.history.has_unloaded_history()
        {
            // Keep the original caret in its retained revision while pages are prepended.
            self.cancel_pending_select_search();
            self.jump_to_beginning(cells);
            self.select_mode.as_mut()?.yank = Some(PendingYank::Beginning);
            return Some(ViewAction::Changed);
        }
        let mut mark = Mark::at(cursor, SelectionUnit::Character);
        mark.anchor = match motion {
            CursorMotion::LineEnd => {
                let last = self.logical_line_target(cells, cursor, (count - 1) as isize)?;
                self.move_select_line(cells, last, /*end*/ true)?
            }
            CursorMotion::WordEnd => self
                .move_select_word(cells, cursor, motion, count)
                .or_else(|| self.move_select_line(cells, cursor, /*end*/ true))?,
            CursorMotion::WordForward => {
                // Only the final w stops at a hard line break.
                let last = if count == 1 {
                    cursor
                } else {
                    self.move_select_word(cells, cursor, motion, count - 1)
                        .unwrap_or(cursor)
                };
                let (_, after) =
                    self.selection_endpoint_bounds(cells, last, SelectionUnit::Line)?;
                let next = self.move_select_word(cells, last, motion, /*count*/ 1);
                if let Some(next) =
                    next.filter(|next| next.key == last.key && next.offset < after.offset)
                {
                    // Anchor at the exclusive edge: a one-glyph word can end in
                    // a space hidden by a soft wrap, beyond the last visible glyph.
                    mark.anchor_edges = Some((next, next));
                    next
                } else {
                    self.move_select_line(cells, last, /*end*/ true)?
                }
            }
            CursorMotion::Character(code @ (KeyCode::Left | KeyCode::Right)) => {
                let (first, after) =
                    self.selection_endpoint_bounds(cells, cursor, SelectionUnit::Line)?;
                let mut target = cursor;
                // yl includes the character under the caret. yh excludes it.
                if code == KeyCode::Left {
                    mark.active_edges = Some((cursor, cursor));
                }
                for _ in usize::from(code == KeyCode::Right)..count {
                    let Some(next) = self.move_select_character(cells, target, code) else {
                        break;
                    };
                    if next.key != cursor.key
                        || !(first.offset..after.offset).contains(&next.offset)
                    {
                        break;
                    }
                    target = next;
                }
                target
            }
            CursorMotion::LineStart | CursorMotion::WordBackward => {
                mark.active_edges = Some((cursor, cursor));
                if matches!(motion, CursorMotion::LineStart) {
                    self.move_select_line(cells, cursor, /*end*/ false)?
                } else {
                    self.move_select_word(cells, cursor, motion, count)?
                }
            }
            CursorMotion::Rows(rows @ (-1 | 1)) => {
                mark.unit = SelectionUnit::Line;
                self.logical_line_target(cells, cursor, rows * count as isize)
                    .filter(|target| *target != cursor)?
            }
            CursorMotion::Beginning | CursorMotion::End => {
                mark.unit = SelectionUnit::Line;
                self.select_boundary(cells, matches!(motion, CursorMotion::End))?
            }
            CursorMotion::Rows(_) | CursorMotion::Character(_) => return None,
        };
        if (self.has_dot_focus() && mark.anchor.key != cursor.key)
            || (mark.active_edges.is_some() && mark.anchor == cursor)
        {
            return None;
        }
        self.cancel_pending_select_search();
        self.select_mode.as_mut()?.mark = Some(mark);
        self.sync_select_range(cells);
        Some(self.copy_yank(cells))
    }
}
