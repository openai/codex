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

    pub(super) fn yank_motion(&mut self, motion: CursorMotion) -> Option<ViewAction> {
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
        let (first, after) = self.selection_endpoint_bounds(cells, cursor, SelectionUnit::Line)?;
        mark.anchor = match motion {
            CursorMotion::LineEnd => self.move_select_line(cells, cursor, /*end*/ true)?,
            CursorMotion::WordEnd => self
                .move_select_word(cells, cursor, /*backward*/ false, /*to_end*/ true)
                .or_else(|| self.move_select_line(cells, cursor, /*end*/ true))?,
            CursorMotion::WordForward => {
                // yw stops before the next word, or at this line's end if it is the last word.
                let next = self.move_select_word(
                    cells, cursor, /*backward*/ false, /*to_end*/ false,
                );
                if let Some(next) =
                    next.filter(|next| next.key == cursor.key && next.offset < after.offset)
                {
                    // Anchor at the exclusive edge: a one-glyph word can end in
                    // a space hidden by a soft wrap, beyond the last visible glyph.
                    mark.anchor_edges = Some((next, next));
                    next
                } else {
                    self.move_select_line(cells, cursor, /*end*/ true)?
                }
            }
            CursorMotion::Character(KeyCode::Right) => cursor,
            CursorMotion::Character(KeyCode::Left)
            | CursorMotion::LineStart
            | CursorMotion::WordBackward => {
                // Backward motions exclude the character under the original caret.
                mark.active_edges = Some((cursor, cursor));
                match motion {
                    CursorMotion::WordBackward => self.move_select_word(
                        cells, cursor, /*backward*/ true, /*to_end*/ false,
                    )?,
                    CursorMotion::LineStart => first,
                    _ if cursor.offset > first.offset => self.before_grapheme(cells, cursor),
                    _ => return None,
                }
            }
            CursorMotion::Rows(rows @ (-1 | 1)) => {
                mark.unit = SelectionUnit::Line;
                // Endpoints include empty lines that a character motion would skip.
                if rows < 0 {
                    self.move_selection_endpoint(
                        cells,
                        first,
                        KeyCode::Left,
                        /*preferred_column*/ None,
                    )
                    .filter(|prev| *prev != first)?
                } else if first != after
                    && self.layout(cells, after.index)?.text()[..after.offset].ends_with('\n')
                {
                    after
                } else {
                    self.move_selection_endpoint(
                        cells,
                        after,
                        KeyCode::Right,
                        /*preferred_column*/ None,
                    )
                    .filter(|next| *next != after)?
                }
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
