//! Standalone transcript chrome around the same viewport used by the main conversation.
//!
//! Inline Ctrl+T and the resume preview own their cells here. The viewport exclusively owns
//! scrolling, wrapped layouts, selection, search and the live tail.

use super::*;
use crate::custom_terminal::Frame;
use crate::history_cell::HistoryRenderMode;
use crate::history_cell::is_session_history_prefix_cell;
use crate::keymap::RuntimeKeymap;
use crate::motion::MotionMode;
use crate::transcript_view::TranscriptBookmark;
use crate::transcript_view::TranscriptView;
use crate::transcript_view::ViewAction;
use crossterm::event::KeyEventKind;
use crossterm::event::MouseEventKind;

pub(crate) struct TranscriptOverlay {
    pub(super) view: Box<TranscriptView>,
    pub(crate) motion: MotionMode,
    pub(super) cells: Vec<Arc<dyn HistoryCell>>,
    keymap: PagerKeymap,
    pub(super) highlight_cell: Option<usize>,
    pending_highlight: Option<usize>,
    pub(crate) content_area: Rect,
    // Keep the last painted mouse target even when the next scroll needs a fresh layout.
    scroll_layout_current: bool,
    cursor: Option<(u16, u16)>,
    notice: Option<String>,
    pending_notice_id: Option<u64>,
    pub(crate) dot_panel: DotPanel,
    pub(crate) dot_action: Option<crate::dot::MessageAction>,
    pub(crate) pending_thread_link: Option<codex_protocol::ThreadId>,
    pub(crate) browsing_footer: Option<Line<'static>>,
    find_transcript: Vec<crate::key_hint::KeyBinding>,
    select_transcript: Vec<crate::key_hint::KeyBinding>,
    pub(super) pending_follow_close: Option<(u64, bool)>,
    pending_select_mode: bool,
    is_done: bool,
}

/// Visible regions around the reply reader in its last frame.
#[derive(Clone, Copy, Default)]
pub(crate) struct DotPanel {
    pub(crate) room: Rect,
    pub(crate) replies: Rect,
    pub(crate) composer: Rect,
}

impl Overlay {
    pub(crate) fn set_keymap_bindings(&mut self, keymap: &RuntimeKeymap) {
        if let Self::Transcript(view) = self {
            view.set_keymap_bindings(keymap);
        }
    }
}

impl TranscriptOverlay {
    pub(crate) fn bookmark(&mut self) -> TranscriptBookmark {
        self.view.bookmark(&self.cells)
    }

    pub(crate) fn restore_bookmark(&mut self, bookmark: TranscriptBookmark) {
        self.browsing_footer = None;
        // Following the latest reply uses the viewport height to locate its first row.
        self.scroll_layout_current = false;
        self.set_highlight_cell(/*cell*/ None);
        self.view.restore_bookmark(bookmark);
    }

    pub(crate) fn set_presentation(&mut self, detailed: bool, mode: HistoryRenderMode) {
        self.view.set_presentation(detailed, mode);
    }

    pub(crate) fn is_detailed(&self) -> bool {
        self.view.is_detailed()
    }

    pub(crate) fn sync_cloud_preview(&mut self, enabled: bool) {
        self.view.sync_cloud_preview(&self.cells, enabled);
    }

    pub(crate) fn new(cells: Vec<Arc<dyn HistoryCell>>, keymap: PagerKeymap) -> Self {
        let mut view = TranscriptView::default();
        view.set_presentation(/*detailed*/ true, HistoryRenderMode::Rich);
        Self {
            view: Box::new(view),
            motion: MotionMode::Reduced,
            cells,
            keymap,
            highlight_cell: None,
            pending_highlight: None,
            content_area: Rect::default(),
            scroll_layout_current: false,
            cursor: None,
            notice: None,
            pending_notice_id: None,
            dot_panel: DotPanel::default(),
            dot_action: None,
            pending_thread_link: None,
            browsing_footer: None,
            find_transcript: Vec::new(),
            select_transcript: Vec::new(),
            pending_follow_close: None,
            pending_select_mode: false,
            is_done: false,
        }
    }

    pub(crate) fn render_body(&mut self, area: Rect, buf: &mut Buffer) {
        self.content_area = area;
        self.view.render(area, buf, &self.cells);
    }

    pub(crate) fn render(&mut self, area: Rect, buf: &mut Buffer) {
        Clear.render(area, buf);
        let browsing = self.browsing_footer.is_some()
            && !self.has_active_interaction()
            && self.view.history != TranscriptHistoryState::Failed;
        let mut body = area;
        if self.is_dot_exchange() {
            body.height = area.height.saturating_sub(self.reply_footer_height());
        } else {
            let header = Rect::new(area.x, area.y, area.width, area.height.min(/*other*/ 1));
            Span::from("/ ".repeat(area.width as usize / 2))
                .dim()
                .render(header, buf);
            "/ T R A N S C R I P T".dim().render(header, buf);
            body.y = area.y.saturating_add(/*rhs*/ 1);
            body.height = area.height.saturating_sub(if browsing { 2 } else { 5 });
        }
        self.scroll_layout_current = !browsing && !self.has_active_interaction();
        self.render_body(body, buf);
        if self.pending_select_mode {
            self.pending_select_mode = false;
            if self.view.begin_select_mode(&self.cells) {
                self.view.render(self.content_area, buf, &self.cells);
            } else {
                self.is_done = true;
            }
        }
        if let Some(index) = self.pending_highlight.take() {
            self.view.ensure_entry_visible(&self.cells, index);
            self.view.render(self.content_area, buf, &self.cells);
        }
        let status = Rect::new(
            area.x,
            self.content_area.bottom(),
            area.width,
            /*height*/ 1,
        )
        .intersection(area);
        let status = if self.is_dot_exchange() {
            crate::bottom_pane::inset_footer_hint_area(status)
        } else {
            status
        };
        self.cursor = None;
        if browsing && let Some(footer) = &self.browsing_footer {
            Widget::render(footer, status, buf);
            return;
        }
        let hints = Rect::new(area.x, status.bottom(), area.width, /*height*/ 2).intersection(area);
        let latest_navigation = self
            .keymap
            .primary_hint("jump_bottom", &self.keymap.jump_bottom)
            .map_or_else(String::new, |hint| {
                format!("{} latest", hint.display_label())
            });
        if let Some(mut footer) =
            self.view
                .footer_with_navigation(status.width, self.motion, &latest_navigation)
        {
            self.cursor = footer
                .cursor_column
                .map(|column| (status.x + column, status.y));
            if let Some(notice) = &self.notice {
                let notice = Line::from(notice.clone()).dim();
                if self.view.is_search_editing() {
                    footer.text.lines.truncate(/*len*/ 1);
                    footer.text.lines.push(notice);
                } else {
                    footer.text = notice.into();
                }
            }
            Paragraph::new(footer.text).render(
                Rect::new(status.x, status.y, status.width, /*height*/ 3).intersection(area),
                buf,
            );
        } else {
            if let Some(notice) = &self.notice {
                Line::from(notice.as_str()).dim().render(status, buf);
            } else {
                self.view
                    .status_line_with_navigation(
                        &format!(
                            "{} select",
                            crate::keymap::START_TRANSCRIPT_SELECTION.display_label()
                        ),
                        self.motion,
                    )
                    .render(status, buf);
            }
            self.render_hints(hints, buf);
        }
    }

    /// Paint a reader into its host's frame. Return the delay for the next animation or search tick.
    pub(crate) fn paint(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
    ) -> Option<std::time::Duration> {
        self.view.prepare_width(area.width);
        let scanning = self.view.advance_search(&self.cells);
        self.render(area, frame.buffer);
        if let Some(cursor) = self.cursor {
            frame.set_cursor_position(cursor);
        }
        let loading = self.view.loading_in_footer() && self.motion == MotionMode::Animated;
        (scanning || loading).then_some(crate::tui::TARGET_FRAME_INTERVAL)
    }

    pub(crate) fn draw(&mut self, tui: &mut tui::Tui) -> Result<()> {
        self.dot_panel = DotPanel::default();
        let mut delay = None;
        tui.draw(u16::MAX, |frame| {
            delay = self.paint(frame, frame.area());
            frame.image_placements.extend(self.view.image_placements());
        })?;
        if let Some(delay) = delay {
            tui.frame_requester().schedule_frame_in(delay);
        }
        Ok(())
    }

    pub(crate) fn can_scroll_without_refresh(
        &self,
        event: &TuiEvent,
        live_key: Option<ActiveCellTranscriptKey>,
    ) -> bool {
        // Page and half-page distances depend on the current footer and sticky prompt header.
        let down = match event {
            TuiEvent::Key(key) if self.keymap.scroll_up.is_pressed(*key) => false,
            TuiEvent::Key(key) if self.keymap.scroll_down.is_pressed(*key) => true,
            TuiEvent::Mouse(mouse) if mouse.kind == MouseEventKind::ScrollUp => false,
            TuiEvent::Mouse(mouse) if mouse.kind == MouseEventKind::ScrollDown => true,
            _ => return false,
        };
        self.scroll_layout_current
            && self.browsing_footer.is_none()
            && !self.has_active_interaction()
            && self.pending_highlight.is_none()
            && self.pending_follow_close.is_none()
            && live_key.is_none_or(|key| key.cacheable)
            && self.view.can_scroll_without_refresh(&self.cells, live_key)
            && !(down && self.view.prompt_header_height_changed(&self.cells))
    }

    pub(crate) fn handle_event(
        &mut self,
        tui: &mut tui::Tui,
        event: TuiEvent,
    ) -> Result<Option<u64>> {
        let completed_copy = self.prepare_event(tui, &event);
        // Apply a queued prompt jump before navigation can move away from it.
        if matches!(
            event,
            TuiEvent::Draw | TuiEvent::Resize(_) | TuiEvent::FocusGained | TuiEvent::Resume
        ) || ((self.pending_select_mode || self.pending_highlight.is_some())
            && (matches!(&event, TuiEvent::Key(key) if key.kind != KeyEventKind::Release)
                || matches!(&event, TuiEvent::Mouse(mouse) if mouse.kind != MouseEventKind::Moved)))
        {
            self.draw(tui)?;
        }
        self.handle_input(tui, event);
        Ok(completed_copy)
    }

    pub(crate) fn prepare_event(&mut self, tui: &mut tui::Tui, event: &TuiEvent) -> Option<u64> {
        let completed_copy = if let Some(completion) = tui.clipboard.poll() {
            let id = completion.0;
            self.finish_pending_copy(completion);
            Some(id)
        } else {
            None
        };
        if matches!(event, TuiEvent::Resume | TuiEvent::FocusLost) {
            self.view.cancel_primary();
            self.view.end_drag();
        }
        if matches!(event, TuiEvent::Draw)
            && (self.view.tick_selection(&self.cells)
                || !self.pending_select_mode && self.view.advance_history_scroll(&self.cells))
        {
            tui.frame_requester()
                .schedule_frame_in(crate::tui::TARGET_FRAME_INTERVAL);
        }
        completed_copy
    }

    pub(crate) fn handle_input(&mut self, tui: &mut tui::Tui, event: TuiEvent) {
        let was_following = self.view.is_following();
        let action = match event {
            TuiEvent::Key(key) => self.handle_key(key),
            TuiEvent::Mouse(mut mouse) => {
                if matches!(
                    mouse.kind,
                    MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                ) {
                    mouse.column = self.content_area.x;
                    mouse.row = self.content_area.bottom().saturating_sub(1);
                }
                self.view.primary_selection = tui.primary_selection_available();
                self.view.handle_mouse(mouse, &self.cells)
            }
            TuiEvent::Paste(text) => {
                if self.view.is_select_mode() && !self.view.is_search_editing() {
                    return;
                }
                if self.view.is_search_editing() {
                    self.view.end_selection(&self.cells);
                }
                self.view.paste_search(&text).then_some(ViewAction::Changed)
            }
            TuiEvent::Draw
            | TuiEvent::Resize(_)
            | TuiEvent::FocusGained
            | TuiEvent::Resume
            | TuiEvent::FocusLost => None,
        };
        if let Some(action) = action {
            self.apply_action(tui, action);
            // Returning to the latest reply can add or remove the sticky prompt header.
            if !was_following && self.view.is_following() {
                self.scroll_layout_current = false;
            }
            tui.frame_requester().schedule_frame();
        }
    }

    pub(crate) fn is_done(&self) -> bool {
        self.is_done
    }
    pub(crate) fn dot_tail_is_visible(&mut self) -> bool {
        !self.is_dot_exchange() && self.view.dot_tail_is_visible(&self.cells)
    }

    pub(crate) fn is_scrolled_to_bottom(&self) -> bool {
        self.view.is_following()
    }

    pub(crate) fn set_keymap_bindings(&mut self, keymap: &RuntimeKeymap) {
        self.keymap.clone_from(&keymap.pager);
        self.find_transcript.clone_from(&keymap.app.find_transcript);
        self.select_transcript
            .clone_from(&keymap.app.select_transcript);
        self.view.set_keymap_bindings(keymap);
    }

    pub(crate) fn begin_search(&mut self) {
        self.view.begin_search();
    }

    pub(crate) fn begin_select_mode(&mut self) {
        self.pending_select_mode = true;
    }

    pub(crate) fn is_search_editing(&self) -> bool {
        self.view.is_search_editing()
    }

    pub(crate) fn is_select_mode(&self) -> bool {
        self.pending_select_mode || self.view.is_select_mode()
    }

    pub(crate) fn owns_interaction_key(&self, key: KeyEvent) -> bool {
        self.pending_select_mode || self.view.owns_interaction_key(key)
    }

    pub(crate) fn has_active_interaction(&self) -> bool {
        if self.is_dot_exchange() {
            return true;
        }
        self.pending_select_mode || self.view.has_active_interaction()
    }

    pub(crate) fn pending_follow_id(&self) -> Option<u64> {
        self.pending_follow_close.map(|(id, _)| id)
    }

    pub(crate) fn needs_history(&mut self) -> bool {
        self.view.needs_history(&self.cells)
    }

    pub(crate) fn history_state(&self) -> TranscriptHistoryState {
        self.view.history
    }

    pub(crate) fn set_history_state(
        &mut self,
        state: TranscriptHistoryState,
    ) -> TranscriptHistoryState {
        // Only a page delivered to the active overlay may write to the clipboard.
        if state == TranscriptHistoryState::Complete && self.view.is_yanking_history() {
            self.view.cancel_beginning();
        }
        self.update_history(state).0
    }

    /// Finish any clipboard operation in the active reader and return the next request, if needed.
    pub(crate) fn finish_history_page(
        &mut self,
        tui: &mut tui::Tui,
        inserted: std::ops::Range<usize>,
        motion: MotionMode,
        state: TranscriptHistoryState,
    ) -> Option<TranscriptHistoryState> {
        let (previous, action) = self.update_history(state);
        self.view
            .reveal_older_page(&self.cells, inserted, motion, /*active*/ None);
        if let ViewAction::Copy(_) = action {
            self.apply_action(tui, action);
        }
        // Continue past an empty page before drawing, just as for a jump to the beginning.
        if state != TranscriptHistoryState::Partial {
            return None;
        }
        if previous == TranscriptHistoryState::LoadingBeginning {
            return Some(previous);
        }
        self.view
            .waiting_for_older_page()
            .then_some(TranscriptHistoryState::LoadingOlder)
    }

    fn update_history(
        &mut self,
        state: TranscriptHistoryState,
    ) -> (TranscriptHistoryState, ViewAction) {
        if state == TranscriptHistoryState::Failed {
            self.view.cancel_beginning();
        }
        let previous = std::mem::replace(&mut self.view.history, state);
        if previous == TranscriptHistoryState::LoadingBeginning
            && state == TranscriptHistoryState::Complete
        {
            if self.view.is_select_mode() {
                return (previous, self.view.finish_jump_to_beginning(&self.cells));
            }
            self.view.jump_to_entry(&self.cells, /*index*/ 0);
        }
        (previous, ViewAction::Changed)
    }

    pub(crate) fn should_load_older(&mut self, key: KeyEvent) -> bool {
        self.should_load_from_start(key)
            || (self.view.needs_history(&self.cells)
                && [
                    &self.keymap.scroll_up,
                    &self.keymap.page_up,
                    &self.keymap.half_page_up,
                ]
                .iter()
                .any(|bindings| bindings.is_pressed(key)))
    }

    pub(crate) fn should_load_from_start(&self, key: KeyEvent) -> bool {
        self.keymap.jump_top.is_pressed(key)
    }

    pub(crate) fn insert_cell(&mut self, cell: Arc<dyn HistoryCell>) {
        if self.is_dot_exchange() {
            return;
        }
        self.cells.push(cell);
    }

    /// Insert old history after the session header; stable viewport anchors keep their content.
    pub(crate) fn prepend(&mut self, cells: Vec<Arc<dyn HistoryCell>>) -> usize {
        if cells.is_empty() {
            return 0;
        }
        let index = self
            .cells
            .iter()
            .rposition(|cell| is_session_history_prefix_cell(cell.as_ref()))
            .map_or(/*default*/ 0, |index| index + 1);
        self.insert_history_page(index, cells);
        index
    }

    pub(crate) fn insert_history_page(&mut self, index: usize, cells: Vec<Arc<dyn HistoryCell>>) {
        if self.is_dot_exchange() {
            return;
        }
        let added = cells.len();
        // Older history can supply a sticky prompt without changing the tail.
        self.scroll_layout_current = false;
        self.cells.splice(index..index, cells);
        for highlight in [&mut self.highlight_cell, &mut self.pending_highlight] {
            if let Some(highlight) = highlight.as_mut().filter(|highlight| **highlight >= index) {
                *highlight += added;
            }
        }
        self.view.set_highlight(self.highlight_cell);
        self.view.history_loaded(&self.cells, index..index + added);
    }

    pub(crate) fn dot_view(&mut self) -> &mut TranscriptView {
        &mut self.view
    }

    pub(crate) fn dot_cells(&self) -> &[Arc<dyn HistoryCell>] {
        &self.cells
    }

    pub(crate) fn focus_dot_message_at(&mut self, position: ratatui::layout::Position) {
        self.view.focus_dot_message_at(&self.cells, position);
    }

    pub(crate) fn dot_composer_focused(&self) -> bool {
        self.view.reply_focus == Some(crate::dot::ReplyFocus::Composer)
    }

    pub(crate) fn is_dot_exchange(&self) -> bool {
        self.view.reply_focus.is_some()
    }

    fn reply_footer_height(&self) -> u16 {
        if self.view.is_search_editing() { 2 } else { 1 }
    }

    pub(crate) fn reply_panel_height(&mut self, width: u16, available: u16) -> Option<u16> {
        // Leave room for the divider, a readable body and the footer in either half.
        let cap = available.div_ceil(2);
        let chrome = self.reply_footer_height() + 1;
        if cap < chrome + 3 {
            return None;
        }
        // Keep one empty row above the hints when the entire exchange fits.
        let rows = self
            .view
            .dot_content_height(&self.cells, width, cap - chrome);
        Some((chrome + rows + 1).min(cap))
    }

    pub(crate) fn replace_dot_exchange(
        &mut self,
        mut cells: Vec<Arc<dyn HistoryCell>>,
        state: TranscriptHistoryState,
        focus: Option<usize>,
    ) {
        use crate::dot::irc::DotMessageCell;

        self.browsing_footer = Some(Line::from("Replies · Esc back"));
        let old: std::collections::HashMap<_, _> = self
            .cells
            .iter()
            .filter_map(|cell| {
                let dot = DotMessageCell::from_cell(cell.as_ref())?;
                Some((dot.message.id.as_str(), (dot, cell)))
            })
            .collect();
        let mut initial_focus = None;
        for (index, cell) in cells.iter_mut().enumerate() {
            let Some(dot) = DotMessageCell::from_cell(cell.as_ref()) else {
                continue;
            };
            if old.is_empty() {
                initial_focus = Some(index);
            } else if let Some(&(previous, retained)) = old.get(dot.message.id.as_str())
                && previous == dot
            {
                *cell = Arc::clone(retained);
            }
        }
        if !self.has_same_cells(&cells) {
            self.replace_projection(cells);
            self.view.refresh_dot_reading(&self.cells);
        }
        if let Some(index) = focus.or(initial_focus) {
            self.view.focus_dot_entry(&self.cells, index);
        }
        if self.set_history_state(state) == TranscriptHistoryState::LoadingBeginning
            && state == TranscriptHistoryState::Complete
        {
            self.pending_highlight = None;
        }
    }

    pub(crate) fn has_same_cells(&self, cells: &[Arc<dyn HistoryCell>]) -> bool {
        cells.len() == self.cells.len()
            && cells
                .iter()
                .zip(&self.cells)
                .all(|(a, b)| Arc::ptr_eq(a, b))
    }

    pub(crate) fn replace_cells(&mut self, cells: Vec<Arc<dyn HistoryCell>>) {
        if self.is_dot_exchange() {
            return;
        }
        self.replace_projection(cells);
    }

    fn replace_projection(&mut self, cells: Vec<Arc<dyn HistoryCell>>) {
        if let Some(upload) = self.view.pending_dot_anchor(&self.cells) {
            self.view.reanchor_dot_file(&cells, Some(&upload));
        }
        self.view.refresh_dot_find(&self.cells, &cells);
        self.scroll_layout_current = false;
        self.cells = cells;
        self.view.history_loaded(&self.cells, 0..0);
        self.highlight_cell = self
            .highlight_cell
            .filter(|index| *index < self.cells.len());
        self.pending_highlight = self
            .pending_highlight
            .filter(|index| *index < self.cells.len());
        self.view.set_highlight(self.highlight_cell);
    }

    pub(crate) fn regroup_stream(
        &mut self,
        start: usize,
        ordered: &[Arc<dyn HistoryCell>],
        fragments: usize,
        consolidated: Arc<dyn HistoryCell>,
    ) {
        if fragments < ordered.len() {
            let range = start..start + ordered.len();
            self.view.retain_before_regroup(&self.cells, range.clone());
            self.cells[range].clone_from_slice(ordered);
        }
        self.regroup_cells(start..start + fragments, consolidated);
    }

    /// Grouping may change compact previews; retain the reader's revision before replacing cells.
    pub(crate) fn regroup_cells(
        &mut self,
        range: std::ops::Range<usize>,
        consolidated: Arc<dyn HistoryCell>,
    ) {
        self.view
            .replace_group(&self.cells, range.clone(), &consolidated);
        self.consolidate_cells(range, consolidated);
    }

    /// The removed tail's index continues to identify the live group that absorbed its calls.
    pub(crate) fn absorb_tail_into_live(&mut self, previous_revision: u64, hydrated_revision: u64) {
        self.view
            .absorb_tail_into_live(&self.cells, previous_revision, hydrated_revision);
        self.cells.pop();
    }

    pub(crate) fn consolidate_cells(
        &mut self,
        range: std::ops::Range<usize>,
        consolidated: Arc<dyn HistoryCell>,
    ) {
        let end = range.end.min(self.cells.len());
        let start = range.start.min(end);
        if start == end {
            return;
        }
        self.view
            .replace_range(&self.cells, start..end, &consolidated);
        for highlight in [&mut self.highlight_cell, &mut self.pending_highlight] {
            *highlight = highlight.map(|index| {
                if index < start {
                    index
                } else if index < end {
                    start
                } else {
                    index - (end - start - 1)
                }
            });
        }
        self.scroll_layout_current = false;
        self.cells.splice(start..end, [consolidated]);
        self.view.set_highlight(self.highlight_cell);
    }

    pub(crate) fn sync_live_tail(
        &mut self,
        width: u16,
        key: Option<ActiveCellTranscriptKey>,
        compute_lines: impl FnOnce(u16) -> Option<Vec<HyperlinkLine>>,
    ) -> bool {
        self.view.sync_live_tail(width, key, compute_lines)
    }

    pub(crate) fn sync_search_live_tail(
        &mut self,
        width: u16,
        key: Option<ActiveCellTranscriptKey>,
        compute_lines: impl FnOnce(u16) -> Option<Vec<HyperlinkLine>>,
    ) {
        self.view.sync_search_live_tail(width, key, compute_lines);
    }

    pub(crate) fn set_highlight_cell(&mut self, cell: Option<usize>) {
        self.highlight_cell = cell.filter(|index| *index < self.cells.len());
        self.pending_highlight = self.highlight_cell;
        self.view.set_highlight(self.highlight_cell);
    }

    /// Apply prompt navigation before scrolling, even when both keys precede the next draw.
    pub(crate) fn scroll(&mut self, rows: isize) {
        if let Some(index) = self.pending_highlight.take() {
            self.view.ensure_entry_visible(&self.cells, index);
        }
        self.view.scroll(&self.cells, rows);
    }

    fn handle_key(&mut self, key: KeyEvent) -> Option<ViewAction> {
        if key.kind == KeyEventKind::Release {
            return None;
        }
        if self.is_dot_exchange() && key.code == KeyCode::Esc && !self.view.has_active_interaction()
        {
            self.is_done = true;
            return Some(ViewAction::Changed);
        }
        if !self.view.is_search_editing()
            && !self.view.is_select_mode()
            && (!self.view.has_active_interaction() || !self.view.owns_interaction_key(key))
            && self.keymap.find.is_pressed(key)
        {
            self.view.begin_search();
            return Some(ViewAction::Changed);
        }
        if !self.view.is_search_editing()
            && !self.view.is_select_mode()
            && self.find_transcript.is_pressed(key)
        {
            self.view.begin_search();
            return Some(ViewAction::Changed);
        }
        if !self.view.is_search_editing()
            && !self.view.is_select_mode()
            && self.select_transcript.is_pressed(key)
        {
            self.begin_select_mode();
            return Some(ViewAction::Changed);
        }
        if self.view.is_select_mode() && !self.view.is_search_editing() {
            let close =
                self.keymap.close.is_pressed(key) || self.keymap.close_transcript.is_pressed(key);
            if !matches!(key.code, KeyCode::Char('1'..='9') if close)
                && let Some(action) = self.view.handle_select_mode_key(key, &self.cells)
            {
                return Some(action);
            }
            if self.keymap.find.is_pressed(key) || self.find_transcript.is_pressed(key) {
                self.view.begin_search();
                return Some(ViewAction::Changed);
            }
            if close {
                self.is_done = true;
            }
            return Some(ViewAction::Changed);
        }
        if self.view.has_active_interaction()
            && let Some(action) = self.view.handle_key(key, &self.cells)
        {
            return Some(action);
        }
        if self.keymap.close.is_pressed(key) || self.keymap.close_transcript.is_pressed(key) {
            self.is_done = true;
            return Some(ViewAction::Changed);
        }
        if self.navigate_pager(key) {
            return Some(ViewAction::Changed);
        }
        self.view.handle_key(key, &self.cells)
    }

    pub(crate) fn navigate_pager(&mut self, key: KeyEvent) -> bool {
        self.view.navigate_pager(key, &self.cells, &self.keymap)
    }

    pub(crate) fn cancel_pending_jump(&mut self) {
        // The select-mode handler consumes Escape to cancel the yank, not leave the reader.
        if !self.view.is_yanking_history() {
            self.view.cancel_beginning();
        }
    }

    fn finish_select_follow(&mut self, close_overlay: bool) {
        if self.view.has_dot_focus() {
            self.view.end_select_mode();
            return;
        }
        self.view.jump_to_latest();
        if close_overlay {
            self.is_done = true;
        }
    }

    fn apply_action(&mut self, tui: &mut tui::Tui, action: ViewAction) {
        self.notice = None;
        self.pending_notice_id = None;
        let resume_following = matches!(action, ViewAction::CopyAndFollow(_));
        let close_overlay = self.view.is_select_mode() || self.browsing_footer.is_some();
        if matches!(action, ViewAction::ExitSelectMode) {
            self.is_done = true;
        } else if let Some((_, result)) = self.view.copy_action(
            tui,
            &self.cells,
            &action,
            crate::clipboard_copy::CopyFormat::Markdown,
        ) {
            if resume_following {
                match result {
                    Ok(crate::clipboard_copy::CopyStatus::Confirmed) => {
                        self.pending_follow_close = None;
                        self.finish_select_follow(close_overlay);
                    }
                    Ok(crate::clipboard_copy::CopyStatus::Pending(id)) => {
                        self.pending_follow_close = Some((id, close_overlay));
                    }
                    Ok(
                        crate::clipboard_copy::CopyStatus::Unconfirmed
                        | crate::clipboard_copy::CopyStatus::Busy,
                    )
                    | Err(_) => {}
                }
            }
            self.show_copy_notice(result);
        } else if let ViewAction::Dot(action) = action {
            self.dot_action = Some(action);
        } else if let ViewAction::OpenLink(url) = action {
            if let Some(thread_id) = crate::thread_links::thread_id(&url) {
                self.pending_thread_link = Some(thread_id);
            } else if let Err(error) = webbrowser::open(&url) {
                self.notice = Some(format!("Could not open link: {error}"));
            }
        }
    }

    pub(super) fn show_copy_notice(&mut self, result: crate::clipboard_copy::worker::CopyResult) {
        self.pending_notice_id = match &result {
            Ok(crate::clipboard_copy::CopyStatus::Pending(id)) => Some(*id),
            _ => None,
        };
        self.notice = Some(match result {
            Ok(status) => status.message("selection"),
            Err(error) => error,
        });
    }

    pub(super) fn finish_pending_copy(
        &mut self,
        completion: &(u64, crate::clipboard_copy::worker::CopyResult),
    ) {
        let close_overlay = match self.pending_follow_close {
            Some((id, close_overlay)) if id == completion.0 => {
                self.pending_follow_close = None;
                Some(close_overlay)
            }
            Some((id, _)) if id < completion.0 => {
                self.pending_follow_close = None;
                None
            }
            _ => None,
        };
        let follow = self
            .view
            .finish_copy(&self.cells, completion, /*current*/ true);
        // Whole-message copies have no selection ticket. Only the request that owns
        // the displayed notice may replace it, even if the selection has moved.
        if let Some(id) = self.pending_notice_id {
            if id == completion.0 {
                self.show_copy_notice(
                    completion
                        .1
                        .clone()
                        .map_err(|error| format!("Copy failed: {error}")),
                );
            } else if id < completion.0 {
                self.pending_notice_id = None;
                self.notice = None;
            }
        }
        if follow == Some(true) {
            self.finish_select_follow(close_overlay.unwrap_or(false));
        }
    }

    fn render_hints(&self, area: Rect, buf: &mut Buffer) {
        let first = Rect::new(area.x, area.y, area.width, /*height*/ 1).intersection(area);
        render_navigation_hints(first, buf, &self.keymap);
        let second = Rect::new(area.x, first.bottom(), area.width, /*height*/ 1).intersection(area);
        let mut pairs = vec![(
            first_or_empty(&self.keymap, "close", &self.keymap.close),
            "close",
        )];
        if !self.keymap.find.is_empty() {
            pairs.push((
                first_or_empty(&self.keymap, "find", &self.keymap.find),
                "find",
            ));
        }
        pairs.push((vec![key_hint::plain(KeyCode::Esc).into()], "browse prompts"));
        if self.highlight_cell.is_some() {
            pairs.push((vec![key_hint::plain(KeyCode::Right).into()], "to edit next"));
            pairs.push((
                vec![key_hint::plain(KeyCode::Enter).into()],
                "to edit message",
            ));
        }
        render_key_hints(second, buf, &pairs);
    }
}
