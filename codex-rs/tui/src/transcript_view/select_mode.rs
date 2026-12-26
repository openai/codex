//! Keyboard-owned transcript cursor and mark state over the existing selection snapshot.
//!
//! An empty `Selection` is the caret. Marking only records its fixed and active anchors here;
//! copying, retained revisions, serialization, and asynchronous completion remain owned by
//! `Selection`. A numeric prefix applies to the next relative motion, with or without a mark.

use super::*;
use crate::bottom_pane::VimCounts;
use crate::key_hint::KeyBindingListExt;
use crate::terminal_hyperlinks::ReaderLink;
use crate::text_selection::SelectionUnit;
use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyEventKind;
use crossterm::event::KeyModifiers;
use ratatui::buffer::Buffer;
use ratatui::buffer::CellWidth;
use ratatui::layout::Rect;
use unicode_segmentation::UnicodeSegmentation;

mod blocks;
mod motion;
pub(super) mod table;
mod yank;

#[derive(Clone, Copy, Default)]
pub(super) struct SelectMode {
    count: VimCounts,
    pub(super) mark: Option<Mark>,
    pub(super) yank: Option<PendingYank>,
    pub(super) preferred_column: Option<u16>,
    pub(super) table_caret: Option<table::CellPosition>,
    pub(super) search_origin: Option<SelectSearchOrigin>,
}

/// Only an unmarked caret may wait for a motion or for `yg` to reach the oldest page.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum PendingYank {
    Motion,
    Beginning,
}

#[derive(Clone, Copy)]
pub(super) struct Mark {
    anchor: Anchor,
    active: Anchor,
    anchor_edges: Option<(Anchor, Anchor)>,
    active_edges: Option<(Anchor, Anchor)>,
    unit: SelectionUnit,
    scope: Scope,
}

#[derive(Clone, Copy)]
enum Scope {
    Text,
    Table(table::TableMark),
    Block(blocks::BlockMark),
}

impl Mark {
    fn at(cursor: Anchor, unit: SelectionUnit) -> Self {
        Self {
            anchor: cursor,
            active: cursor,
            anchor_edges: None,
            active_edges: None,
            unit,
            scope: Scope::Text,
        }
    }

    fn table(self) -> Option<table::TableMark> {
        match self.scope {
            Scope::Table(table) => Some(table),
            Scope::Text | Scope::Block(_) => None,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct SelectSearchOrigin {
    pub(super) mark: Option<Mark>,
    pub(super) preferred_column: Option<u16>,
    pub(super) table_caret: Option<table::CellPosition>,
    pub(super) start: Anchor,
    pub(super) end: Anchor,
}

#[derive(Clone, Copy)]
enum CursorMotion {
    Character(KeyCode),
    Rows(isize),
    WordForward,
    WordBackward,
    WordEnd,
    LineStart,
    LineEnd,
    Beginning,
    End,
}

fn pager_motion(
    keymap: &crate::keymap::RuntimeKeymap,
    key: KeyEvent,
    area_height: u16,
) -> Option<CursorMotion> {
    let pager = &keymap.pager;
    if pager.jump_top.is_pressed(key) {
        return Some(CursorMotion::Beginning);
    }
    if pager.jump_bottom.is_pressed(key) {
        return Some(CursorMotion::End);
    }
    let page = isize::try_from(area_height.saturating_sub(1).max(1)).unwrap_or(isize::MAX);
    let half = isize::try_from(area_height.div_ceil(2)).unwrap_or(isize::MAX);
    [
        (&pager.scroll_up, -1),
        (&pager.scroll_down, 1),
        (&pager.page_up, -page),
        (&pager.page_down, page),
        (&pager.half_page_up, -half),
        (&pager.half_page_down, half),
    ]
    .into_iter()
    .find_map(|(action_bindings, rows)| {
        action_bindings
            .is_pressed(key)
            .then_some(CursorMotion::Rows(rows))
    })
}

impl SelectMode {
    pub(super) fn cancel_pending(&mut self) {
        self.count = VimCounts::default();
        self.yank = None;
    }

    pub(super) fn clear_mark(&mut self) {
        self.table_caret = self
            .mark
            .take()
            .and_then(Mark::table)
            .map(|table| table.active)
            .or(self.table_caret);
        self.preferred_column = None;
    }

    pub(super) fn cursor(self, selection: &Selection) -> Anchor {
        self.mark.map_or(selection.end, |mark| mark.active)
    }

    fn cursor_position(self, cursor: Anchor, layout: &TextLayout) -> (usize, u16) {
        let row = layout
            .row_for_offset(cursor.offset)
            .saturating_add_signed(cursor.row_bias.saturating_neg());
        let column = self
            .padding_column(layout.width)
            .unwrap_or_else(|| layout.column_for_offset_on_row(row, cursor.offset));
        (row, column)
    }

    fn padding_column(self, width: u16) -> Option<u16> {
        self.mark
            .and_then(|mark| mark.table().map(|table| table.active))
            .or(self.table_caret)
            .and_then(|cell| cell.padding_column)
            .map(|column| column.min(width.saturating_sub(1)))
    }
}

impl TranscriptView {
    /// Enter at the accepted Find hit, preferring the bottommost visible selectable position.
    pub(crate) fn begin_select_mode(&mut self, cells: &[Arc<dyn HistoryCell>]) -> bool {
        if self.dot_focus.is_some() || self.begin_dot_navigation(cells) {
            return true;
        }
        if self.select_mode.is_some() {
            return true;
        }
        self.copy_mode = None;
        let has_range = self.has_selection_range();
        if self.selection.is_none() {
            let cursor = self
                .search
                .match_anchor()
                .or_else(|| {
                    self.visible.iter().rev().find_map(|visible| {
                        let offset = visible.layout.first_cursor_position(visible.row)?;
                        Some(Anchor {
                            key: visible.key,
                            index: visible.index,
                            offset,
                            row_bias: visible.layout.row_for_offset(offset) as isize
                                - visible.row as isize,
                        })
                    })
                })
                .or_else(|| self.select_boundary(cells, /*end*/ true));
            let Some(cursor) = cursor else {
                return false;
            };
            let snapshot = self.capture_snapshot(cells);
            self.held_reading = None;
            self.selection = Some(Selection::keyboard(snapshot, cursor));
        }
        // Only a successful selection supersedes pending navigation.
        self.cancel_beginning();
        if self.position == Position::Latest {
            self.hold_position();
        }
        self.select_mode = Some(SelectMode::default());
        if has_range {
            self.adopt_select_mouse_range();
        } else if self.search.is_reading() {
            self.accept_search_into_select_mode(cells);
        }
        self.reveal_select_cursor(cells);
        true
    }

    pub(crate) fn is_select_mode(&self) -> bool {
        if self.dot_focus.is_some() {
            return true;
        }
        self.select_mode.is_some()
    }

    pub(crate) fn cancel_vim_count(&mut self) {
        if let Some(mode) = &mut self.select_mode {
            mode.count = VimCounts::default();
        }
    }

    pub(crate) fn is_yanking_history(&self) -> bool {
        self.select_mode
            .is_some_and(|mode| mode.yank == Some(PendingYank::Beginning))
    }

    /// Finish the original operator only after the oldest page has joined the snapshot.
    pub(crate) fn finish_jump_to_beginning(
        &mut self,
        cells: &[Arc<dyn HistoryCell>],
    ) -> ViewAction {
        if self.has_dot_focus() && self.select_mode.is_none() {
            self.focus_first_dot_message(cells);
        } else if let Some(mode) = &mut self.select_mode {
            if mode.yank == Some(PendingYank::Beginning) {
                mode.yank = None;
                return self
                    .yank_motion(CursorMotion::Beginning, /*count*/ 1)
                    .unwrap_or(ViewAction::Changed);
            }
            self.move_select_cursor(cells, CursorMotion::Beginning, /*count*/ 1);
        } else {
            self.jump_to_beginning(cells);
        }
        ViewAction::Changed
    }

    /// Leave the mode while retaining its displayed revision at the paused reading position.
    pub(crate) fn end_select_mode(&mut self) {
        if self.select_mode.take().is_none() {
            return;
        }
        self.cancel_beginning();
        if self.position == Position::Latest {
            self.hold_position();
        }
        if let Some(selection) = self.selection.take() {
            self.held_reading = Some(selection.snapshot);
        }
    }

    pub(crate) fn handle_select_mode_key(
        &mut self,
        key: KeyEvent,
        cells: &[Arc<dyn HistoryCell>],
    ) -> Option<ViewAction> {
        if key.kind == KeyEventKind::Release {
            return None;
        }
        let (code, modifiers) = crate::key_hint::normalize_key_parts(key.code, key.modifiers);
        let pressed = key.kind == KeyEventKind::Press;
        let yank = code == KeyCode::Char('y') && modifiers == KeyModifiers::NONE;
        if !pressed && (yank || self.select_mode.is_some_and(|mode| mode.yank.is_some())) {
            return Some(ViewAction::Changed);
        }
        let keymap = &self.disclosure.keymap;
        let mut count = VimCounts::default();
        if let Some(mode) = &mut self.select_mode {
            let bound_digit = matches!(code, KeyCode::Char('1'..='9'))
                && (keymap.app.find_transcript.is_pressed(key)
                    || keymap.pager.find.is_pressed(key)
                    || pager_motion(keymap, key, self.area.height).is_some());
            if mode.yank != Some(PendingYank::Beginning)
                && !bound_digit
                && !keymap.pager.mark_markdown.is_pressed(key)
                && mode.count.push_digit(key)
            {
                if mode.yank.is_some() {
                    mode.count.freeze();
                }
                return Some(ViewAction::Changed);
            }
            count = std::mem::take(&mut mode.count);
        }
        let pending = self.select_mode.as_mut().and_then(|mode| mode.yank.take());
        if pending == Some(PendingYank::Beginning) {
            self.cancel_beginning();
        }
        if code == KeyCode::Esc && modifiers.is_empty() && (pending.is_some() || count.active()) {
            return Some(ViewAction::Changed);
        }
        let pending_yank = pending == Some(PendingYank::Motion);
        if self.dot_focus.is_some()
            && let Some(action) = self.dot_key(key, cells)
        {
            return Some(action);
        }
        let yank_lines = (pending_yank && yank)
            || (pressed
                && code == KeyCode::Char('y')
                && modifiers == KeyModifiers::SHIFT
                && self.can_yank_lines());
        let mode = self.select_mode.as_mut()?;
        if yank && !pending_yank && mode.mark.is_none() {
            count.start_operator();
            mode.count = count;
            mode.yank = Some(PendingYank::Motion);
            self.cancel_beginning();
            return Some(ViewAction::Changed);
        }
        let count = count.value();
        if yank_lines
            && mode.mark.is_none_or(|mark| {
                matches!(mark.scope, Scope::Text) && mark.unit != SelectionUnit::Line
            })
            && !self
                .selection
                .as_ref()
                .is_some_and(Selection::has_table_scope)
        {
            // yy and Y include the current line in their count, unlike yj.
            if mode.mark.is_none()
                && count > 1
                && let Some(action) = self.yank_motion(CursorMotion::Rows(1), count - 1)
            {
                return Some(action);
            }
            // V toggles an existing line mark off. Keep whole lines and structured
            // Markdown/table marks intact so their clipboard payload survives.
            self.start_select_mark(cells, SelectionUnit::Line);
            return Some(self.copy_yank(cells));
        }
        if crate::text_selection::is_copy_key(key)
            || yank
            || yank_lines
            || (pressed && code == KeyCode::Enter && modifiers == KeyModifiers::NONE)
        {
            let Some(text) = self.selected_text(cells).filter(|text| !text.is_empty()) else {
                if code == KeyCode::Enter {
                    // Motion can take the caret outside the last painted rows before Enter.
                    if let Some(selection) = &self.selection
                        && let Some(layout) = self.layout(cells, self.resolve(cells, selection.end))
                        && let Some(link) = self.select_cursor_link_in(&layout)
                    {
                        return Some(ViewAction::from(link));
                    }
                    return Some(self.exit_select_mode());
                }
                return Some(ViewAction::Changed);
            };
            return Some(if code == KeyCode::Enter {
                ViewAction::CopyAndFollow(text)
            } else {
                ViewAction::Copy(text)
            });
        }
        if pressed && code == KeyCode::Esc && modifiers == KeyModifiers::NONE {
            if self.select_mode.is_some_and(|mode| mode.mark.is_some()) {
                self.clear_select_mark();
                return Some(ViewAction::Changed);
            }
            return Some(self.exit_select_mode());
        }
        if pressed && code == KeyCode::Char('q') && modifiers == KeyModifiers::NONE {
            return Some(self.exit_select_mode());
        }
        if pressed && code == KeyCode::Char('/') && modifiers == KeyModifiers::NONE {
            self.begin_search();
            return Some(ViewAction::Changed);
        }
        if pressed
            && matches!(code, KeyCode::Char('v') | KeyCode::Char(' '))
            && modifiers == KeyModifiers::NONE
        {
            if self.table_mark().is_some() && code == KeyCode::Char('v') {
                self.start_select_cell_text(cells);
            } else {
                self.start_select_mark(cells, SelectionUnit::Character);
            }
            return Some(ViewAction::Changed);
        }
        if pressed && code == KeyCode::Char('v') && modifiers == KeyModifiers::SHIFT {
            self.start_select_mark(cells, SelectionUnit::Line);
            return Some(ViewAction::Changed);
        }
        if pressed
            && self.disclosure.keymap.pager.mark_markdown.is_pressed(key)
            && self.toggle_markdown(cells)
        {
            return Some(ViewAction::Changed);
        }
        if pressed && self.change_block_level(cells, code, modifiers) {
            return Some(ViewAction::Changed);
        }
        if pressed && code == KeyCode::Char('o') && modifiers == KeyModifiers::NONE {
            self.swap_select_ends(cells);
            return Some(ViewAction::Changed);
        }
        if code == KeyCode::Char('n')
            && matches!(modifiers, KeyModifiers::NONE | KeyModifiers::SHIFT)
            && self.repeat_select_search(cells, modifiers == KeyModifiers::SHIFT)
        {
            return Some(ViewAction::Changed);
        }

        let shift_arrow = modifiers == KeyModifiers::SHIFT
            && matches!(
                code,
                KeyCode::Left | KeyCode::Right | KeyCode::Up | KeyCode::Down
            );
        if shift_arrow && self.select_mode.is_some_and(|mode| mode.mark.is_none()) {
            self.start_select_mark(cells, SelectionUnit::Character);
        }
        let motion = match (code, modifiers) {
            (
                KeyCode::Left | KeyCode::Right | KeyCode::Up | KeyCode::Down,
                KeyModifiers::NONE | KeyModifiers::SHIFT,
            ) => {
                if matches!(code, KeyCode::Up | KeyCode::Down) {
                    CursorMotion::Rows(if code == KeyCode::Up { -1 } else { 1 })
                } else if shift_arrow && self.marked_block().is_some() {
                    return Some(ViewAction::Changed);
                } else {
                    CursorMotion::Character(code)
                }
            }
            (KeyCode::Char('h'), KeyModifiers::NONE) => CursorMotion::Character(KeyCode::Left),
            (KeyCode::Char('l'), KeyModifiers::NONE) => CursorMotion::Character(KeyCode::Right),
            (KeyCode::Char('k'), KeyModifiers::NONE) => CursorMotion::Rows(-1),
            (KeyCode::Char('j'), KeyModifiers::NONE) => CursorMotion::Rows(1),
            (KeyCode::Char('w'), KeyModifiers::NONE) => CursorMotion::WordForward,
            (KeyCode::Char('b'), KeyModifiers::NONE) => CursorMotion::WordBackward,
            (KeyCode::Char('e'), KeyModifiers::NONE) => CursorMotion::WordEnd,
            (KeyCode::Home | KeyCode::Char('0'), KeyModifiers::NONE) => CursorMotion::LineStart,
            (KeyCode::End, KeyModifiers::NONE)
            | (KeyCode::Char('$'), KeyModifiers::NONE | KeyModifiers::SHIFT) => {
                CursorMotion::LineEnd
            }
            (KeyCode::PageUp, KeyModifiers::NONE) | (KeyCode::Char('b'), KeyModifiers::CONTROL) => {
                CursorMotion::Rows(
                    -isize::try_from(self.area.height.saturating_sub(1).max(1))
                        .unwrap_or(isize::MAX),
                )
            }
            (KeyCode::PageDown, KeyModifiers::NONE)
            | (KeyCode::Char('f'), KeyModifiers::CONTROL) => CursorMotion::Rows(
                isize::try_from(self.area.height.saturating_sub(1).max(1)).unwrap_or(isize::MAX),
            ),
            (KeyCode::Char('u'), KeyModifiers::CONTROL) => CursorMotion::Rows(
                -isize::try_from(self.area.height.div_ceil(2)).unwrap_or(isize::MAX),
            ),
            (KeyCode::Char('d'), KeyModifiers::CONTROL) => CursorMotion::Rows(
                isize::try_from(self.area.height.div_ceil(2)).unwrap_or(isize::MAX),
            ),
            (KeyCode::Char('g'), KeyModifiers::NONE) | (KeyCode::Home, KeyModifiers::CONTROL) => {
                CursorMotion::Beginning
            }
            (KeyCode::Char('g'), KeyModifiers::SHIFT) => CursorMotion::End,
            (KeyCode::End, KeyModifiers::CONTROL) => CursorMotion::End,
            _ if !self.is_search_editing() => {
                pager_motion(&self.disclosure.keymap, key, self.area.height)?
            }
            _ => return None,
        };
        if pending_yank && !shift_arrow {
            return Some(
                self.yank_motion(motion, count)
                    .unwrap_or(ViewAction::Changed),
            );
        }
        // Tables step cell by cell. Dot row motions must stay in the same message.
        let step_by_step = self.table_mark().is_some()
            || matches!(motion, CursorMotion::Character(_))
            || (self.has_dot_focus() && matches!(motion, CursorMotion::Rows(_)));
        if count > 1 && step_by_step {
            let mut previous = None;
            for _ in 0..count {
                self.move_select_cursor(cells, motion, /*count*/ 1);
                let mode = self.select_mode?;
                let anchor = mode.cursor(self.selection.as_ref()?);
                let cursor = (anchor, mode.padding_column(self.area.width));
                if previous == Some(cursor) {
                    break;
                }
                previous = Some(cursor);
            }
        } else {
            self.move_select_cursor(cells, motion, count);
        }
        Some(ViewAction::Changed)
    }

    pub(crate) fn finish_select_copy(&mut self) {
        if self.has_dot_focus() {
            self.end_select_mode();
            return;
        }
        self.jump_to_latest();
    }

    fn exit_select_mode(&mut self) -> ViewAction {
        self.end_select_mode();
        self.close_search_after_select_mode();
        if self.dot_focus.is_some() {
            return ViewAction::Changed;
        }

        ViewAction::ExitSelectMode
    }

    fn start_select_mark(&mut self, cells: &[Arc<dyn HistoryCell>], unit: SelectionUnit) {
        self.cancel_pending_select_search();
        let Some(mut mode) = self.select_mode else {
            return;
        };
        let Some(selection) = self.selection.as_ref() else {
            return;
        };
        let cursor = mode.cursor(selection);
        mode.mark = match mode.mark {
            Some(mark) if mark.unit == unit && matches!(mark.scope, Scope::Text) => {
                self.clear_select_mark();
                return;
            }
            Some(mark) if matches!(mark.scope, Scope::Text) => Some(Mark {
                anchor_edges: None,
                active_edges: None,
                unit,
                ..mark
            }),
            _ => Some(Mark::at(cursor, unit)),
        };
        mode.preferred_column = None;
        mode.table_caret = None;
        self.select_mode = Some(mode);
        self.sync_select_range(cells);
    }

    fn clear_select_mark(&mut self) {
        self.cancel_pending_select_search();
        let Some(mode) = &mut self.select_mode else {
            return;
        };
        let Some(selection) = &mut self.selection else {
            return;
        };
        let cursor = mode.cursor(selection);
        mode.clear_mark();
        selection.set_keyboard_range(cursor, cursor);
    }

    fn swap_select_ends(&mut self, cells: &[Arc<dyn HistoryCell>]) {
        self.cancel_pending_select_search();
        let Some(mode) = &mut self.select_mode else {
            return;
        };
        let Some(mark) = &mut mode.mark else {
            return;
        };
        std::mem::swap(&mut mark.anchor, &mut mark.active);
        std::mem::swap(&mut mark.anchor_edges, &mut mark.active_edges);
        match &mut mark.scope {
            Scope::Text => {}
            Scope::Table(table) => std::mem::swap(&mut table.anchor, &mut table.active),
            Scope::Block(block) => block.swap(),
        }
        mode.preferred_column = None;
        // A mouse sweep can include bytes beyond both pointer glyphs. Swapping
        // changes which endpoint moves, but only motion should resize the range.
        let swept = self
            .selection
            .as_ref()
            .and_then(|s| s.mouse_endpoints.map(|(a, b)| (s.end, s.start, (b, a))));
        self.sync_select_range(cells);
        if let (Some(selection), Some((start, end, pointers))) = (&mut self.selection, swept) {
            selection.start = start;
            selection.end = end;
            selection.mouse_endpoints = Some(pointers);
        }
        self.reveal_select_cursor(cells);
    }

    pub(super) fn reveal_select_cursor(&mut self, cells: &[Arc<dyn HistoryCell>]) {
        let Some(mode) = self.select_mode else {
            return;
        };
        let Some(selection) = self.selection.as_ref() else {
            return;
        };
        let cursor = mode.cursor(selection);
        let snapshot = self.snapshot_cells();
        let cells = snapshot.as_deref().unwrap_or(cells);
        let index = self.resolve(cells, cursor);
        let row = self.layout(cells, index).map_or(/*default*/ 0, |layout| {
            layout
                .row_for_offset(cursor.offset)
                .saturating_add_signed(cursor.row_bias.saturating_neg())
        });
        let start = self.start(cells);
        let height = self.area.height + u16::from(self.prompt_header_target.is_some());
        let width = self.area.width;
        let detailed = self.detailed;
        let has_header =
            |index| height >= 4 && prompt_header::line(cells, index, width, detailed).is_some();
        let painted_start = self
            .visible
            .first()
            .is_some_and(|first| (first.index, first.row) == start);
        let end = self
            .visible
            .last()
            .filter(|_| painted_start)
            .map(|last| (last.index, last.row))
            .unwrap_or_else(|| {
                let last_row = height.saturating_sub(1 + u16::from(has_header(start.0))) as isize;
                self.move_rows(cells, start.0, start.1, last_row)
            });
        if (index, row) < start
            || ((index, row) == start
                && matches!(self.position, Position::Latest)
                && !painted_start
                && self.prompt_header_target.is_none()
                && has_header(start.0))
        {
            self.position = Position::Reading(Anchor { index, ..cursor });
        } else if (index, row) > end {
            let context = height.saturating_sub(1) as isize;
            let (mut index, mut row) = self.move_rows(cells, index, row, -context);
            // A newly pinned prompt consumes one of the rows available to the cursor.
            if has_header(index) {
                (index, row) = self.move_rows(cells, index, row, /*rows*/ 1);
            }
            if let Some(layout) = self.layout(cells, index) {
                self.read_from_row(cells, index, row, &layout);
            }
        }
    }

    pub(super) fn render_select_cursor(&self, buf: &mut Buffer) {
        let (Some(mode), Some(selection)) = (self.select_mode, self.selection.as_ref()) else {
            return;
        };
        let cursor = mode.cursor(selection);
        let Some(visible) = self.visible.iter().find(|line| line.key == cursor.key) else {
            return;
        };
        let (row, column) = mode.cursor_position(cursor, &visible.layout);
        let Some(y) = self
            .visible
            .iter()
            .position(|line| line.key == cursor.key && line.row == row)
        else {
            return;
        };
        if column < self.area.width {
            let area = Rect::new(
                self.area.x + column,
                self.rows_area.y + y as u16,
                /*width*/ 1,
                /*height*/ 1,
            );
            let mut cursor = crate::style::selection_style();
            if !self.is_search_editing() && self.select_cursor_link_in(&visible.layout).is_some() {
                let point = area.as_position();
                let areas = self.link_areas_at(point);
                Self::highlight_link(buf, &areas);
                // The fallback cursor is itself reversed. Keep it opposite its neighbors.
                if !matches!(areas.as_slice(), [only] if only.width == buf[point].cell_width()) {
                    cursor = buf[point].style().bold().not_dim().not_reversed();
                }
            }
            buf.set_style(area, cursor.not_underlined());
        }
    }

    fn select_cursor_link_in(&self, layout: &TextLayout) -> Option<ReaderLink> {
        let mode = self.select_mode?;
        if mode.mark.is_some() || matches!(self.content, RenderContent::Document) {
            return None;
        }
        let (row, column) = mode.cursor_position(self.selection.as_ref()?.end, layout);
        if column >= self.area.width {
            return None;
        }
        self.reader_destination(layout.raw_link_at(row, column)?)
    }

    pub(super) fn select_cursor_link(&self) -> Option<ReaderLink> {
        let key = self.selection.as_ref()?.end.key;
        let visible = self.visible.iter().find(|row| row.key == key)?;
        self.select_cursor_link_in(&visible.layout)
    }

    pub(super) fn adopt_select_mouse_range(&mut self) {
        self.cancel_pending_select_search();
        let has_range = self.has_selection_range();
        let Some(selection) = &self.selection else {
            return;
        };
        let (start, end, unit) = (selection.start, selection.end, selection.unit());
        let mouse_endpoints = selection.mouse_endpoints;
        let snapshot = self.snapshot_cells();
        let cells = snapshot.as_deref().unwrap_or_default();
        let mark = has_range.then(|| {
            if let Some((anchor, active)) = mouse_endpoints {
                return Mark {
                    active,
                    ..Mark::at(anchor, unit)
                };
            }
            if self.anchor_order(cells, start) <= self.anchor_order(cells, end) {
                let active = self.before_grapheme(cells, end);
                let anchor_end = self
                    .selection_endpoint_bounds(cells, start, unit)
                    .map_or(start, |edges| edges.1);
                let active_start = self
                    .selection_endpoint_bounds(cells, active, unit)
                    .map_or(active, |edges| edges.0);
                Mark {
                    anchor: start,
                    active,
                    anchor_edges: Some((start, anchor_end)),
                    active_edges: Some((active_start, end)),
                    unit,
                    scope: Scope::Text,
                }
            } else {
                let anchor = self.before_grapheme(cells, start);
                let anchor_start = self
                    .selection_endpoint_bounds(cells, anchor, unit)
                    .map_or(anchor, |edges| edges.0);
                let active_end = self
                    .selection_endpoint_bounds(cells, end, unit)
                    .map_or(end, |edges| edges.1);
                Mark {
                    anchor,
                    active: end,
                    anchor_edges: Some((anchor_start, start)),
                    active_edges: Some((end, active_end)),
                    unit,
                    scope: Scope::Text,
                }
            }
        });
        if let Some(mode) = &mut self.select_mode {
            mode.cancel_pending();
            mode.preferred_column = None;
            mode.mark = mark;
            mode.table_caret = None;
        }
    }

    pub(super) fn move_select_cursor_to_search_match(
        &mut self,
        mut anchor: Anchor,
        layout: &TextLayout,
        cells: &[Arc<dyn HistoryCell>],
    ) {
        if self.has_dot_focus()
            && self
                .selection
                .as_ref()
                .is_some_and(|s| s.start.key != anchor.key)
        {
            return;
        }
        let text = layout.text();
        let containing = text
            .grapheme_indices(/*is_extended*/ true)
            .rfind(|(offset, _)| *offset <= anchor.offset)
            .map(|(offset, _)| offset);
        anchor.offset = containing
            .filter(|offset| layout.is_cursor_position(*offset))
            .or_else(|| {
                text.grapheme_indices(/*is_extended*/ true)
                    .map(|(offset, _)| offset)
                    .find(|offset| *offset >= anchor.offset && layout.is_cursor_position(*offset))
            })
            .or_else(|| {
                text.grapheme_indices(/*is_extended*/ true)
                    .map(|(offset, _)| offset)
                    .rfind(|offset| layout.is_cursor_position(*offset))
            })
            .unwrap_or(anchor.offset);

        let (Some(mut mode), Some(mut selection)) =
            (self.select_mode.take(), self.selection.take())
        else {
            return;
        };
        if let Some(origin) = mode.search_origin.take() {
            mode.mark = origin.mark;
            mode.preferred_column = origin.preferred_column;
            selection.set_keyboard_range(origin.start, origin.end);
        }
        mode.preferred_column = None;
        mode.table_caret = None;
        if mode
            .mark
            .is_some_and(|mark| !matches!(mark.scope, Scope::Text))
        {
            mode.mark = None;
        }
        if let Some(mark) = &mut mode.mark {
            mark.active = anchor;
            mark.active_edges = None;
        } else {
            selection.set_keyboard_range(anchor, anchor);
        }
        self.select_mode = Some(mode);
        self.selection = Some(selection);
        self.sync_select_range(cells);
        self.reveal_select_cursor(cells);
    }
}

#[cfg(test)]
#[path = "select_mode_tests.rs"]
mod tests;
