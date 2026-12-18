//! Cursor motions and marked-range derivation for keyboard transcript selection.

use super::table::TableMarkKind;
use super::*;
use crossterm::event::KeyCode;
use unicode_segmentation::UnicodeSegmentation;

impl TranscriptView {
    pub(super) fn move_select_cursor(
        &mut self,
        cells: &[Arc<dyn HistoryCell>],
        motion: CursorMotion,
        count: usize,
    ) {
        self.cancel_pending_select_search();
        let Some(mut mode) = self.select_mode else {
            return;
        };
        if !matches!(motion, CursorMotion::Beginning) {
            self.cancel_beginning();
        }
        let Some(selection) = self.selection.as_ref() else {
            return;
        };
        let cursor = mode.cursor(selection);
        let motion = match motion {
            CursorMotion::Rows(rows) => CursorMotion::Rows(rows * count as isize),
            other => other,
        };
        let snapshot = self.snapshot_cells();
        let cells = snapshot.as_deref().unwrap_or(cells);
        if let Some(mark) = mode.mark
            && let Scope::Block(block) = mark.scope
        {
            self.move_block(cells, mark, block, motion);
            return;
        }
        let next = match motion {
            _ if let Some((mark, table)) =
                mode.mark.and_then(|mark| Some((mark, mark.table()?))) =>
            {
                if table.kind == TableMarkKind::Cells {
                    self.move_select_table(cells, mode, mark, motion);
                    return;
                }
                self.move_cell_text_cursor(
                    cells,
                    mark,
                    table.active,
                    motion,
                    &mut mode.preferred_column,
                )
            }
            CursorMotion::Character(code) => {
                mode.preferred_column = None;
                self.move_select_character(cells, cursor, code)
            }
            CursorMotion::Rows(rows) => {
                let index = self.resolve(cells, cursor);
                let layout = self.layout(cells, index);
                let padding_column = mode.padding_column(self.area.width);
                let column = mode.preferred_column.or(padding_column).or_else(|| {
                    layout.as_ref().map(|layout| {
                        let row = layout
                            .row_for_offset(cursor.offset)
                            .saturating_add_signed(cursor.row_bias.saturating_neg());
                        layout.column_for_offset_on_row(row, cursor.offset)
                    })
                });
                mode.preferred_column = column;
                self.move_select_rows(cells, cursor, rows, column)
            }
            CursorMotion::WordForward | CursorMotion::WordBackward | CursorMotion::WordEnd => {
                mode.preferred_column = None;
                self.move_select_word(cells, cursor, motion, count)
            }
            CursorMotion::LineStart | CursorMotion::LineEnd => {
                mode.preferred_column = None;
                let end = matches!(motion, CursorMotion::LineEnd);
                let rows = if end { count - 1 } else { 0 };
                self.logical_line_target(cells, cursor, rows as isize)
                    .and_then(|line| self.move_select_line(cells, line, end))
            }
            CursorMotion::Beginning | CursorMotion::End => {
                mode.preferred_column = None;
                if matches!(motion, CursorMotion::Beginning)
                    && !self.has_dot_focus()
                    && self.history.has_unloaded_history()
                {
                    self.jump_to_beginning(cells);
                }
                self.select_boundary(cells, matches!(motion, CursorMotion::End))
            }
        };
        let Some(next) = next else {
            self.select_mode = Some(mode);
            return;
        };
        if self.dot_focus.is_some() && cursor.key != next.key {
            return;
        }

        if let Some(mark) = &mut mode.mark {
            mark.active = next;
            mark.active_edges = None;
        } else if let Some(selection) = &mut self.selection
            && (next != cursor || mode.table_caret.is_none())
        {
            mode.table_caret = None;
            selection.set_keyboard_range(next, next);
        }
        self.select_mode = Some(mode);
        self.sync_select_range(cells);
        self.reveal_select_cursor(cells);
    }

    pub(super) fn move_select_character(
        &mut self,
        cells: &[Arc<dyn HistoryCell>],
        cursor: Anchor,
        code: KeyCode,
    ) -> Option<Anchor> {
        let mut index = self.resolve(cells, cursor);
        let layout = self.layout(cells, index)?;
        let offset = layout
            .text()
            .floor_char_boundary(cursor.offset.min(layout.text().len()));
        let local = match code {
            KeyCode::Left if offset > 0 => selectable_graphemes(&layout.text()[..offset])
                .rfind(|(offset, _)| layout.is_cursor_position(*offset))
                .map(|(offset, _)| offset),
            KeyCode::Right if offset < layout.text().len() => {
                selectable_graphemes(&layout.text()[offset..])
                    .filter(|(next, _)| layout.is_cursor_position(offset + *next))
                    .find(|(next, _)| cursor.row_bias != 0 || *next > 0)
                    .map(|(next, _)| offset + next)
            }
            _ => None,
        };
        if let Some(offset) = local {
            return Some(Anchor {
                key: self.entry_key(cells, index),
                index,
                offset,
                row_bias: 0,
            });
        }
        loop {
            index = match code {
                KeyCode::Left => index.checked_sub(1)?,
                KeyCode::Right => index + 1,
                _ => return None,
            };
            let next = self.layout(cells, index)?;
            let offset = match code {
                KeyCode::Left => selectable_graphemes(next.text())
                    .rfind(|(offset, _)| next.is_cursor_position(*offset))
                    .map(|(offset, _)| offset),
                KeyCode::Right => selectable_graphemes(next.text())
                    .find(|(offset, _)| next.is_cursor_position(*offset))
                    .map(|(offset, _)| offset),
                _ => None,
            };
            if let Some(offset) = offset {
                return Some(Anchor {
                    key: self.entry_key(cells, index),
                    index,
                    offset,
                    row_bias: 0,
                });
            }
        }
    }

    fn move_select_rows(
        &mut self,
        cells: &[Arc<dyn HistoryCell>],
        mut cursor: Anchor,
        rows: isize,
        column: Option<u16>,
    ) -> Option<Anchor> {
        let code = if rows < 0 { KeyCode::Up } else { KeyCode::Down };
        for _ in 0..rows.unsigned_abs() {
            let Some(mut next) = self.move_selection_endpoint(cells, cursor, code, column) else {
                break;
            };
            let index = self.resolve(cells, next);
            if let Some(layout) = self.layout(cells, index) {
                let row = layout
                    .row_for_offset(next.offset)
                    .saturating_add_signed(next.row_bias.saturating_neg());
                next.offset = layout.cursor_position_at(row, column.unwrap_or_default());
                next.row_bias = layout.row_for_offset(next.offset) as isize - row as isize;
            }
            if next == cursor {
                break;
            }
            cursor = next;
        }
        Some(cursor)
    }

    pub(super) fn move_select_word(
        &mut self,
        cells: &[Arc<dyn HistoryCell>],
        cursor: Anchor,
        motion: CursorMotion,
        mut count: usize,
    ) -> Option<Anchor> {
        let backward = matches!(motion, CursorMotion::WordBackward);
        let mut index = self.resolve(cells, cursor);
        let origin_index = index;
        let mut target = None;
        while let Some(layout) = self.layout(cells, index) {
            let text = layout.text();
            let offset = if index == origin_index {
                text.floor_char_boundary(cursor.offset.min(text.len()))
            } else if backward {
                text.len()
            } else {
                0
            };
            let mut words = selectable_words(text);
            while let Some(offset) = if backward {
                words
                    .rfind(|(start, _)| *start < offset)
                    .map(|(start, _)| start)
            } else if matches!(motion, CursorMotion::WordEnd) {
                words
                    .by_ref()
                    .filter_map(|(start, word)| {
                        text[..start + word.len()]
                            .grapheme_indices(/*is_extended*/ true)
                            .next_back()
                            .map(|(offset, _)| offset)
                    })
                    .find(|end| index != origin_index || *end > offset)
            } else {
                words
                    .find(|(start, _)| {
                        index != origin_index
                            || *start > offset
                            || (cursor.row_bias > 0 && *start == offset)
                    })
                    .map(|(start, _)| start)
            } {
                target = Some(Anchor {
                    key: self.entry_key(cells, index),
                    index,
                    offset,
                    row_bias: 0,
                });
                count -= 1;
                if count == 0 {
                    return target;
                }
            }
            if self.has_dot_focus() || (backward && index == 0) {
                break;
            }
            if backward {
                index -= 1;
            } else {
                index += 1;
            }
        }
        target
    }

    /// Walk logical lines, including empty lines that a character motion would skip.
    pub(super) fn logical_line_target(
        &mut self,
        cells: &[Arc<dyn HistoryCell>],
        mut cursor: Anchor,
        rows: isize,
    ) -> Option<Anchor> {
        for _ in 0..rows.unsigned_abs() {
            let (first, after) =
                self.selection_endpoint_bounds(cells, cursor, SelectionUnit::Line)?;
            let (mut edge, key) = if rows < 0 {
                (first, KeyCode::Left)
            } else if self.layout(cells, after.index)?.text()[first.offset..after.offset]
                .ends_with('\n')
            {
                cursor = after;
                continue;
            } else {
                (after, KeyCode::Right)
            };
            loop {
                let next =
                    self.move_selection_endpoint(cells, edge, key, /*preferred_column*/ None)?;
                if next == edge || (self.has_dot_focus() && next.key != cursor.key) {
                    return Some(cursor);
                }
                // Hidden entries and disclosure controls have no source lines.
                let layout = self.layout(cells, next.index)?;
                if layout.text_row_count() > 0 && (!layout.disclosure || !layout.text().is_empty())
                {
                    cursor = next;
                    break;
                }
                edge = next;
            }
        }
        Some(cursor)
    }

    pub(super) fn move_select_line(
        &mut self,
        cells: &[Arc<dyn HistoryCell>],
        cursor: Anchor,
        end: bool,
    ) -> Option<Anchor> {
        let index = self.resolve(cells, cursor);
        let layout = self.layout(cells, index)?;
        let range = SelectionUnit::Line.range(layout.text(), cursor.offset);
        let offset = if end {
            let end = range.end.saturating_sub(usize::from(
                range.end > range.start
                    && layout.text().as_bytes().get(range.end - 1) == Some(&b'\n'),
            ));
            layout.text()[range.start..end]
                .grapheme_indices(/*is_extended*/ true)
                .next_back()
                .map_or(range.start, |(offset, _)| range.start + offset)
        } else {
            range.start
        };
        Some(Anchor {
            key: self.entry_key(cells, index),
            index,
            offset,
            row_bias: 0,
        })
    }

    pub(super) fn select_boundary(
        &mut self,
        cells: &[Arc<dyn HistoryCell>],
        end: bool,
    ) -> Option<Anchor> {
        let mut entries = if let Some(focus) = &self.dot_focus {
            let index = focus.index_in(cells)?;
            index..index + 1
        } else {
            0..cells.len() + usize::from(self.layout(cells, cells.len()).is_some())
        };
        while let Some(index) = if end {
            entries.next_back()
        } else {
            entries.next()
        } {
            let layout = self.layout(cells, index)?;
            let offset = if end {
                selectable_graphemes(layout.text())
                    .rfind(|(offset, _)| layout.is_cursor_position(*offset))
                    .map(|(offset, _)| offset)
            } else {
                selectable_graphemes(layout.text())
                    .find(|(offset, _)| layout.is_cursor_position(*offset))
                    .map(|(offset, _)| offset)
            };
            if let Some(offset) = offset {
                return Some(Anchor {
                    key: self.entry_key(cells, index),
                    index,
                    offset,
                    row_bias: 0,
                });
            }
        }
        None
    }

    pub(in crate::transcript_view) fn sync_select_range(&mut self, cells: &[Arc<dyn HistoryCell>]) {
        let Some(mark) = self.select_mode.and_then(|mode| mode.mark) else {
            return;
        };
        let snapshot = self.snapshot_cells();
        let cells = snapshot.as_deref().unwrap_or(cells);
        if let Scope::Block(block) = mark.scope {
            self.sync_block_range(cells, mark, block);
            return;
        }
        if let Some(table) = mark.table() {
            self.sync_select_table(cells, mark, table);
            return;
        }
        let after_anchor = self.after_grapheme(cells, mark.anchor);
        let after_active = self.after_grapheme(cells, mark.active);
        let origin = match mark.unit {
            _ if mark.anchor_edges.is_some() => mark.anchor_edges,
            SelectionUnit::Character => Some((mark.anchor, after_anchor)),
            SelectionUnit::Word | SelectionUnit::Line => {
                self.selection_bounds(cells, mark.anchor, mark.unit)
            }
        };
        let Some(origin) = origin else { return };
        let active_line = (mark.unit == SelectionUnit::Line)
            .then(|| self.selection_bounds(cells, mark.active, SelectionUnit::Line))
            .flatten();
        let Some(mut selection) = self.selection.take() else {
            return;
        };
        let anchor_order = self.anchor_order(cells, mark.anchor);
        let active_order = self.anchor_order(cells, mark.active);
        let forward = anchor_order <= active_order;
        let (start, end) = match mark.unit {
            SelectionUnit::Character | SelectionUnit::Word => {
                if forward {
                    (
                        origin.0,
                        mark.active_edges.map_or(after_active, |edges| edges.1),
                    )
                } else {
                    (
                        mark.active_edges.map_or(mark.active, |edges| edges.0),
                        origin.1,
                    )
                }
            }
            SelectionUnit::Line => {
                let Some(active) = active_line else {
                    self.selection = Some(selection);
                    return;
                };
                if forward {
                    (
                        origin.0,
                        mark.active_edges.map_or(active.1, |edges| edges.1),
                    )
                } else {
                    (
                        mark.active_edges.map_or(active.0, |edges| edges.0),
                        origin.1,
                    )
                }
            }
        };
        selection.set_keyboard_marked_range(start, end, origin, mark.unit);
        self.pin_selection_range(cells, &mut selection);
        self.selection = Some(selection);
    }

    fn after_grapheme(&mut self, cells: &[Arc<dyn HistoryCell>], anchor: Anchor) -> Anchor {
        let index = self.resolve(cells, anchor);
        let Some(layout) = self.layout(cells, index) else {
            return anchor;
        };
        let offset = layout
            .text()
            .floor_char_boundary(anchor.offset.min(layout.text().len()));
        let row = layout
            .row_for_offset(offset)
            .saturating_add_signed(anchor.row_bias.saturating_neg());
        let offset = layout.after_cursor_grapheme(row, offset);
        Anchor {
            key: self.entry_key(cells, index),
            index,
            offset,
            row_bias: 0,
        }
    }

    pub(super) fn before_grapheme(
        &mut self,
        cells: &[Arc<dyn HistoryCell>],
        anchor: Anchor,
    ) -> Anchor {
        self.move_select_character(cells, anchor, KeyCode::Left)
            .unwrap_or(anchor)
    }

    pub(super) fn selection_endpoint_bounds(
        &mut self,
        cells: &[Arc<dyn HistoryCell>],
        anchor: Anchor,
        unit: SelectionUnit,
    ) -> Option<(Anchor, Anchor)> {
        if unit == SelectionUnit::Character {
            return Some((anchor, self.after_grapheme(cells, anchor)));
        }
        self.selection_bounds(cells, anchor, unit)
    }

    fn selection_bounds(
        &mut self,
        cells: &[Arc<dyn HistoryCell>],
        anchor: Anchor,
        unit: SelectionUnit,
    ) -> Option<(Anchor, Anchor)> {
        let index = self.resolve(cells, anchor);
        let layout = self.layout(cells, index)?;
        let range = unit.range(layout.text(), anchor.offset);
        Some((
            Anchor {
                key: self.entry_key(cells, index),
                index,
                offset: range.start,
                row_bias: 0,
            },
            Anchor {
                key: self.entry_key(cells, index),
                index,
                offset: range.end,
                row_bias: 0,
            },
        ))
    }

    pub(super) fn anchor_order(
        &self,
        cells: &[Arc<dyn HistoryCell>],
        anchor: Anchor,
    ) -> (usize, usize) {
        (self.resolve(cells, anchor), anchor.offset)
    }
}

fn selectable_graphemes(text: &str) -> impl DoubleEndedIterator<Item = (usize, &str)> {
    text.grapheme_indices(/*is_extended*/ true)
        .filter(|(_, grapheme)| !grapheme.contains('\n'))
}

pub(super) fn selectable_words(text: &str) -> impl DoubleEndedIterator<Item = (usize, &str)> {
    text.split_word_bound_indices()
        .filter(|(_, word)| word.chars().any(char::is_alphanumeric))
}
