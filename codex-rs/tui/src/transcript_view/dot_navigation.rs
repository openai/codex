//! Message focus uses stable room identities, while the shared selection owns the frozen caret.
use super::*;
use crate::bottom_pane::TranscriptFocus;
use crate::bottom_pane::TranscriptFooter;
use crate::dot::MessageAction;
use crate::dot::ReplyFocus;
use crate::dot::irc::DotMessageCell;
use crate::dot::transport::Message;
use crate::key_hint::KeyBindingListExt;
use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyModifiers;

pub(super) struct Focus {
    id: String,
    request: Option<String>,
    index: usize,
    can_reply: bool,
    notice: Option<&'static str>,
}

fn message_cell(cells: &[Arc<dyn HistoryCell>], index: usize) -> Option<&DotMessageCell> {
    DotMessageCell::from_cell(cells.get(index)?.as_ref())
}

fn focus_row(layout: &TextLayout) -> usize {
    usize::from(layout.separated)
        + layout.dot_frame.as_ref().map_or(0, |frame| {
            frame.focus_rows.start + frame.focus_rows.len().saturating_sub(1) / 2
        })
}

impl Focus {
    fn at(cells: &[Arc<dyn HistoryCell>], index: usize) -> Option<Self> {
        let message_cell = message_cell(cells, index)?;
        let message = &message_cell.message;
        Some(Self {
            id: message.id.clone(),
            request: message.request_id.clone(),
            index,
            can_reply: message.reply_blocked(&message_cell.viewer).is_none(),
            notice: None,
        })
    }

    pub(super) fn index_in(&self, cells: &[Arc<dyn HistoryCell>]) -> Option<usize> {
        if message_cell(cells, self.index).is_some_and(|b| self.matches(b)) {
            Some(self.index)
        } else {
            cells.iter().position(|c| {
                DotMessageCell::from_cell(c.as_ref()).is_some_and(|b| self.matches(b))
            })
        }
    }

    fn matches(&self, b: &DotMessageCell) -> bool {
        self.id == b.message.id || (self.request.is_some() && self.request == b.message.request_id)
    }
}

impl TranscriptView {
    /// Stop measuring as soon as the wrapped text and image rows fill the panel.
    pub(crate) fn dot_content_height(
        &mut self,
        cells: &[Arc<dyn HistoryCell>],
        width: u16,
        cap: u16,
    ) -> u16 {
        self.measured_dot_frame = Some(self.begin_frame(Rect::new(0, 0, width, cap), cells));
        self.prepare_width(width);
        let snapshot = self.snapshot_cells();
        let cells = snapshot.as_deref().unwrap_or(cells);
        let mut height = 0;
        // Conversations can also have a live tail at cells.len().
        for index in 0..=cells.len() {
            if let Some(layout) = self.layout(cells, index) {
                height += layout.row_count();
                if height >= usize::from(cap) {
                    return cap;
                }
            }
        }
        height as u16
    }

    pub(crate) fn render_dot_background(
        &mut self,
        area: Rect,
        buf: &mut Buffer,
        cells: &[Arc<dyn HistoryCell>],
    ) {
        // The smaller viewport must not move keyboard focus to the nearest visible row.
        let focus = self.dot_focus.take();
        let position = self.position;
        if self.is_following() {
            self.hold_position();
        }
        self.render(area, buf, cells);
        self.dot_focus = focus;
        // Restore follow mode, but retain any attachment offset corrected during paint.
        if position == Position::Latest {
            self.position = position;
        }
        buf.set_style(
            area,
            ratatui::style::Style::default().add_modifier(ratatui::style::Modifier::DIM),
        );
    }

    /// The latest projection knows the final request ID, even if it hasn't been painted.
    pub(crate) fn pending_dot_anchor(
        &self,
        cells: &[Arc<dyn HistoryCell>],
    ) -> Option<Arc<Message>> {
        let Position::Reading(anchor) = self.position else {
            return None;
        };
        let dot = message_cell(cells, self.resolve(cells, anchor))?;
        (self.snapshot().is_none() && dot.message.id.starts_with("local:") && dot.has_files())
            .then(|| Arc::clone(&dot.message))
    }

    /// Labels and pixels share a source offset. On reflow or message replacement,
    /// preserve the attachment and the row within it, including repeated file IDs.
    pub(crate) fn reanchor_dot_file(
        &mut self,
        cells: &[Arc<dyn HistoryCell>],
        pending: Option<&Message>,
    ) {
        let Position::Reading(mut anchor) = self.position else {
            self.dot_scroll_layout = None;
            return;
        };
        let mut index = self.resolve(cells, anchor);
        if let Some(upload) = pending {
            if upload.request_id.is_none()
                || message_cell(cells, index).is_some_and(|m| m.message.id == upload.id)
            {
                return;
            }
            // Delivery can move the message past a newer pending send.
            let Some(confirmed) = cells.iter().position(|cell| {
                DotMessageCell::from_cell(cell.as_ref()).is_some_and(|m| {
                    !m.message.id.starts_with("local:")
                        && m.message.account_user_id == upload.account_user_id
                        && m.message.request_id == upload.request_id
                })
            }) else {
                return;
            };
            index = confirmed;
            anchor.index = index;
            anchor.key = EntryKey::cell(&cells[index]);
            self.position = Position::Reading(anchor);
        }
        let scrolled = self.dot_scroll_layout.take();
        let Some(message) = message_cell(cells, index) else {
            return;
        };
        if self.selection.is_some() || !message.has_files() {
            return;
        }
        let previous = pending.unwrap_or(&message.message);
        let Some(old) = scrolled
            .iter()
            .chain(self.visible.iter().map(|row| &row.layout))
            .find(|layout| {
                layout
                    .dot_frame
                    .as_ref()
                    .is_some_and(|frame| frame.message_id == previous.id)
            })
            .cloned()
        else {
            return;
        };
        let row = old.reading_row(anchor.offset, anchor.row_bias);
        let Some(row) = row.checked_sub(usize::from(old.separated)) else {
            return;
        };
        if let Some(frame) = &old.dot_frame
            && let Some((i, before)) = frame
                .files
                .iter()
                .enumerate()
                .rfind(|(_, file)| file.label.start <= row)
            && let Some(layout) = self.layout(cells, index)
            && !Arc::ptr_eq(&layout, &old)
            && let Some(current) = &layout.dot_frame
        {
            // A confirmation assigns file IDs to the previously anonymous uploads.
            let after = if pending.is_some() {
                current.files.get(i)
            } else {
                let occurrence = frame.files[..i]
                    .iter()
                    .filter(|f| f.id == before.id)
                    .count();
                current
                    .files
                    .iter()
                    .filter(|f| f.id == before.id)
                    .nth(occurrence)
            };
            let Some(after) = after else {
                return;
            };
            let mapped = if row >= before.end {
                after.end + (row - before.end)
            } else if row < before.label.end {
                after.label.start + (row - before.label.start).min(after.label.len() - 1)
            } else if after.end == after.label.end {
                after.label.start
            } else {
                // The filename can wrap independently of the thumbnail.
                (after.label.end + (row - before.label.end)).min(after.end - 1)
            };
            let row = (usize::from(layout.separated) + mapped).min(layout.row_count() - 1);
            self.read_from_row(cells, index, row, &layout);
        }
    }

    /// Only request files whose label or thumbnail intersects the painted viewport.
    pub(crate) fn visible_dot_files(&self) -> Vec<String> {
        let mut files = Vec::new();
        if self.image_protocol.is_none()
            || (self.image_protocol == Some(crate::pets::ImageProtocol::Sixel)
                && self.cache.cell_size().is_none())
        {
            return files;
        }
        for rows in self.visible.chunk_by(|a, b| a.index == b.index) {
            let first = &rows[0];
            if let Some(frame) = &first.layout.dot_frame
                && frame.protocol.is_some()
            {
                let separator = usize::from(first.layout.separated);
                for file in &frame.files {
                    if let Some(id) = &file.id
                        && file.downloadable
                        && first.row < file.end + separator
                        && first.row + rows.len() > file.label.start + separator
                    {
                        files.push(id.clone());
                    }
                }
            }
        }
        files
    }

    pub(crate) fn dot_notice(&mut self, id: &str, notice: &'static str) {
        if let Some(focus) = self.dot_focus.as_mut().filter(|f| f.id == id) {
            focus.notice = Some(notice);
        }
    }

    pub(crate) fn has_dot_focus(&self) -> bool {
        self.dot_focus.is_some()
    }

    pub(crate) fn end_dot_navigation(&mut self) {
        if self.dot_focus.take().is_some() {
            self.cancel_beginning();
            self.close_search_after_select_mode();
        }
    }

    pub(crate) fn focus_dot_entry(&mut self, cells: &[Arc<dyn HistoryCell>], index: usize) {
        if let Some(focus) = Focus::at(cells, index) {
            self.hold_position();
            self.dot_focus = Some(focus);
        }
    }

    pub(crate) fn focus_dot_message_at(
        &mut self,
        cells: &[Arc<dyn HistoryCell>],
        position: ScreenPosition,
    ) {
        if !self.area.contains(position) {
            return;
        }
        let snapshot = self.snapshot_cells();
        let cells = snapshot.as_deref().unwrap_or(cells);
        // A live update may have moved the painted message before the press arrives.
        if let Some(row) = self.visible_row(position.y)
            && row.row >= usize::from(row.layout.separated)
            && let Some(frame) = &row.layout.dot_frame
            && let Some(index) = cells.iter().position(|cell| {
                DotMessageCell::from_cell(cell.as_ref())
                    .is_some_and(|cell| cell.message.id == frame.message_id)
            })
        {
            self.cancel_beginning();
            self.dot_focus = Focus::at(cells, index);
        }
    }

    pub(super) fn begin_dot_navigation(&mut self, cells: &[Arc<dyn HistoryCell>]) -> bool {
        let snapshot = self.snapshot_cells();
        let cells = snapshot.as_deref().unwrap_or(cells);
        let focus = if let Some(focus) = self
            .search
            .match_anchor()
            .and_then(|anchor| Focus::at(cells, self.resolve(cells, anchor)))
        {
            Some(focus)
        } else if self.visible.is_empty() {
            cells.len().checked_sub(1).and_then(|i| Focus::at(cells, i))
        } else {
            self.visible
                .iter()
                .rev()
                .filter(|row| row.row >= usize::from(row.layout.separated))
                .find_map(|row| Focus::at(cells, row.index))
        };
        let Some(focus) = focus else {
            return false;
        };
        self.hold_position();
        self.dot_focus = Some(focus);
        true
    }

    pub(super) fn focus_dot_search_result(&mut self, cells: &[Arc<dyn HistoryCell>]) {
        if self.dot_focus.is_some()
            && self.select_mode.is_none()
            && let Some(anchor) = self.search.match_anchor()
            && let Some(focus) = Focus::at(cells, anchor.index)
        {
            self.dot_focus = Some(focus);
        }
    }

    pub(super) fn dot_key(
        &mut self,
        key: KeyEvent,
        cells: &[Arc<dyn HistoryCell>],
    ) -> Option<ViewAction> {
        use KeyCode::*;
        let (code, mods) = crate::key_hint::normalize_key_parts(key.code, key.modifiers);
        let plain = mods.is_empty();
        if self.select_mode.is_none()
            && self.search.is_reading()
            && mods == KeyModifiers::CONTROL
            && matches!(code, Char('n' | 'p'))
        {
            self.handle_search_key(key, cells);
            return Some(ViewAction::Changed);
        }
        if self.dot_focus.is_some()
            && self.select_mode.is_none()
            && ((code == Char('c') && mods == KeyModifiers::CONTROL)
                || (plain && matches!(code, Esc | Char('q'))))
        {
            self.end_dot_navigation();
            return Some(ViewAction::ExitSelectMode);
        }
        let snapshot = self.snapshot_cells();
        let cells = snapshot.as_deref().unwrap_or(cells);
        let focus = self.dot_focus.as_ref()?;
        let index = focus.index_in(cells)?;
        let b = message_cell(cells, index)?;
        let changed = Some(ViewAction::Changed);
        let selecting = self.select_mode.is_some();
        let previous_notice = self.dot_focus.as_mut()?.notice.take();
        if plain && code == Char('c') {
            let selected = self.selected_text(cells).filter(|s| !s.is_empty());
            let text = selected.unwrap_or_else(|| b.sanitized_text().into_owned());
            if !text.is_empty() {
                return Some(ViewAction::Copy(text));
            }
            self.dot_focus.as_mut()?.notice = Some("This message has no text to copy");
            return changed;
        }
        if plain && code == Char('r') {
            if let Some(notice) = b.message.reply_blocked(&b.viewer) {
                self.dot_focus.as_mut()?.notice = Some(notice);
                return changed;
            }
            return Some(ViewAction::Dot(MessageAction::Reply(b.message.id.clone())));
        }
        if selecting {
            if plain && code == Char('/') {
                self.end_select_mode();
                self.begin_search();
                return changed;
            }
            return None;
        }
        if plain && code == Tab && self.reply_focus == Some(ReplyFocus::Messages) {
            self.reply_focus = Some(ReplyFocus::Composer);
            return changed;
        }
        if (plain && code == Char('a'))
            || (code == Char(':') && crate::key_hint::is_plain_text_key_event(key))
        {
            if b.message.id.starts_with("local:") || b.message.deleted_at.is_some() {
                self.dot_focus.as_mut()?.notice =
                    Some("This message is unavailable for reactions.");
                return changed;
            }
            return Some(ViewAction::Dot(MessageAction::React {
                id: b.message.id.clone(),
                from_composer: false,
            }));
        }
        if code == Char('?') {
            let focus = self.dot_focus.as_mut()?;
            focus.notice = previous_notice.is_none().then_some(if self.reply_focus.is_some() {
                "a or : react · + latest · s select · c copy · / find · g/G ends · PgUp/PgDn page · Ctrl+u/d half page"
            } else {
                "a or : react · + latest · j/k move · PgUp/PgDn page · Ctrl+u/d half page · g/G ends · / find · Enter replies"
            });
            return changed;
        }
        if self.disclosure.keymap.pager.find.is_pressed(key) {
            self.begin_search();
            return changed;
        }
        if plain && code == Enter {
            if self.reply_focus.is_some() || b.message.id.starts_with("local:") {
                return changed;
            }
            if b.reply_label.is_some()
                || b.message.reply_to.is_some()
                || b.message
                    .reply_root_message_id
                    .as_ref()
                    .is_some_and(|root| root != &b.message.id)
            {
                return Some(ViewAction::Dot(MessageAction::Exchange(
                    b.message.id.clone(),
                )));
            }
            self.dot_focus.as_mut()?.notice = Some("No replies to this message");
            return changed;
        }
        if plain && code == Char('s') {
            if b.message.content.text.as_deref().is_none_or(str::is_empty) {
                self.dot_focus.as_mut()?.notice = Some("This message has no text to select");
                return changed;
            }
            let layout = self.layout(cells, index)?;
            let offset = self
                .visible
                .iter()
                .filter(|r| r.index == index)
                .find_map(|r| r.layout.first_cursor_position(r.row))
                .or_else(|| {
                    (0..layout.row_count()).find_map(|r| layout.first_cursor_position(r))
                })?;
            let anchor = Anchor {
                key: self.entry_key(cells, index),
                index,
                offset,
                row_bias: 0,
            };
            self.cancel_beginning();
            self.selection = Some(Selection::keyboard(self.capture_snapshot(cells), anchor));
            self.select_mode = Some(SelectMode::default());
            self.reveal_select_cursor(cells);
            return changed;
        }
        let pager = &self.disclosure.keymap.pager;
        let down = pager.scroll_down.is_pressed(key);
        let end =
            pager.jump_bottom.is_pressed(key) || (code == Char('g') && mods == KeyModifiers::SHIFT);
        let top_requested = pager.jump_top.is_pressed(key) || (plain && code == Char('g'));
        if top_requested {
            if self.history.has_unloaded_history() {
                self.jump_to_beginning(cells);
            } else {
                self.focus_first_dot_message(cells);
            }
            return changed;
        }
        let next = if end {
            (0..cells.len())
                .rev()
                .find(|i| message_cell(cells, *i).is_some())
        } else if pager.scroll_up.is_pressed(key) {
            (0..index).rev().find(|i| message_cell(cells, *i).is_some())
        } else if down {
            (index + 1..cells.len())
                .find(|i| message_cell(cells, *i).is_some())
                .or(Some(index))
        } else {
            let page =
                isize::try_from(self.area.height.saturating_sub(1).max(1)).unwrap_or(isize::MAX);
            let half = (page + 1) / 2;
            let delta = [
                (&pager.page_up, -page),
                (&pager.page_down, page),
                (&pager.half_page_up, -half),
                (&pager.half_page_down, half),
            ]
            .into_iter()
            .find_map(|(bindings, delta)| bindings.is_pressed(key).then_some(delta))?;
            self.cancel_beginning();
            let pos = self.start(cells);
            let row = self
                .visible
                .iter()
                .find(|r| r.index == index)
                .map_or(0, |r| r.row);
            let (target, _) = self.move_rows(cells, index, row, delta);
            self.scroll(cells, delta);
            let target = if message_cell(cells, target).is_some() {
                target
            } else {
                pos.0
            };
            self.dot_focus = Focus::at(cells, target).or_else(|| Focus::at(cells, index));
            return changed;
        };
        if let Some(target) = next {
            self.cancel_beginning();
            if (down || end)
                && let Some(layout) = self.layout(cells, target)
            {
                // Reveal the rail while stepping through history. At the last message,
                // include its bottom edge and any attachments or receipt below it.
                let row = if (target + 1..cells.len()).any(|i| message_cell(cells, i).is_some()) {
                    focus_row(&layout)
                } else {
                    layout.row_count().saturating_sub(1)
                };
                let inset = self.area.height.saturating_sub(1) as isize;
                let top = self.move_rows(cells, target, row, -inset);
                if top > self.start(cells)
                    && let Some(first) = self.layout(cells, top.0)
                {
                    self.read_from_row(cells, top.0, top.1, &first);
                }
            } else {
                self.ensure_entry_visible(cells, target);
            }
            self.dot_focus = Focus::at(cells, target);
        }
        changed
    }

    pub(super) fn focus_first_dot_message(&mut self, cells: &[Arc<dyn HistoryCell>]) {
        if let Some(focus) = (0..cells.len()).find_map(|index| Focus::at(cells, index)) {
            self.jump_to_entry(cells, focus.index);
            self.dot_focus = Some(focus);
        }
    }

    pub(super) fn dot_footer(&self, width: u16) -> Option<TranscriptFooter> {
        let focus = self.dot_focus.as_ref();
        let reply = if focus.is_some_and(|focus| focus.can_reply) {
            " · r reply"
        } else {
            ""
        };
        let hints = if self.reply_focus == Some(ReplyFocus::Composer) {
            "Replies · Esc to navigate".into()
        } else if self.reply_focus.is_some() && self.history == TranscriptHistoryState::Failed {
            "Replies · Failed to load · PgUp retry · Esc back".into()
        } else if self.reply_focus.is_some() && self.is_loading_history() {
            "Replies · Loading… · Esc back".into()
        } else if focus.is_none() {
            self.reply_focus?;
            "Replies · Esc back".into()
        } else if self.select_cursor_link().is_some() {
            let full = format!(
                "Select text · Enter open link · v mark · arrows move · c copy{reply} · Esc back"
            );
            if unicode_width::UnicodeWidthStr::width(full.as_str()) <= usize::from(width) {
                full
            } else {
                format!("Enter open link · c copy{reply} · v mark · Esc back")
            }
        } else if self.select_mode.is_some() {
            format!("Select text · v mark · arrows move · c copy{reply} · Esc back")
        } else if self.reply_focus.is_some() && width < 60 {
            format!("Replies{reply} · : react · Tab · Esc · ?")
        } else if self.reply_focus.is_some() {
            format!("Replies · Tab edit · Esc back{reply} · : react · ? help")
        } else if width < 55 {
            format!("Messages · ↑/↓{reply} · : react · s select · c copy · ?")
        } else {
            format!(
                "Messages · ↑/↓ move{reply} · : react · s select · c copy · Enter replies · ? help · Esc edit"
            )
        };
        let notice = focus.and_then(|focus| focus.notice);
        let mut text = notice.map_or(hints, str::to_owned);
        if self.reply_focus.is_some() {
            while unicode_width::UnicodeWidthStr::width(text.as_str()) > usize::from(width)
                && let Some(end) = text.rfind(" · ")
            {
                text.truncate(end);
            }
        }
        let mut line = Line::from(text);
        if self.reply_focus.is_some() && notice.is_none() {
            use ratatui::style::Stylize;
            line = line.dim();
        }
        Some(TranscriptFooter {
            text: line.into(),
            cursor_column: None,
            focus: TranscriptFocus::Keyboard,
        })
    }

    pub(super) fn paint_dot_focus(&mut self, buf: &mut Buffer, cells: &[Arc<dyn HistoryCell>]) {
        if self.reply_focus == Some(ReplyFocus::Composer) {
            return;
        }
        let Some(focus) = &mut self.dot_focus else {
            return;
        };
        if self.selection.is_none()
            && !self.visible.iter().any(|r| {
                r.row >= usize::from(r.layout.separated)
                    && message_cell(cells, r.index).is_some_and(|b| focus.matches(b))
            })
            && let Some(next) = self
                .visible
                .iter()
                .filter(|r| {
                    r.row >= usize::from(r.layout.separated)
                        && message_cell(cells, r.index).is_some()
                })
                .min_by_key(|r| r.index.abs_diff(focus.index))
                .and_then(|r| Focus::at(cells, r.index))
        {
            *focus = next;
        }
        let rail_style = ratatui::style::Style::default()
            .fg(crate::style::accent_color())
            .bold();
        let mut first_visible = true;
        for (y, row) in self.visible.iter().enumerate() {
            let Some(b) = message_cell(cells, row.index).filter(|b| focus.matches(b)) else {
                continue;
            };
            focus.index = row.index;
            focus.can_reply = b.message.reply_blocked(&b.viewer).is_none();
            if b.message.id != focus.id {
                focus.id = b.message.id.clone();
            }
            let y = self.rows_area.y + y as u16;
            let Some(frame) = &row.layout.dot_frame else {
                if self.area.width > 0 {
                    let cell = &mut buf[(self.area.x, y)];
                    if cell.symbol() == " " {
                        cell.set_char('›');
                    }
                    cell.set_fg(crate::style::accent_color());
                }
                continue;
            };
            let Some(message_row) = row.row.checked_sub(usize::from(row.layout.separated)) else {
                continue;
            };
            let x = frame.focus_column;
            if x >= usize::from(self.area.width) {
                continue;
            }
            let x = self.area.x + x as u16;
            // Clear the dim modifier inherited from the IRC gutter before painting focus.
            let rail_style = rail_style.not_dim();
            if message_row == 0
                && let Some(start) = (self.area.x..x).find(|&col| buf[(col, y)].symbol() != " ")
            {
                let badge = rail_style.bg(ratatui::style::Color::Reset).reversed();
                for col in start..x.saturating_sub(1) {
                    buf[(col, y)].set_style(badge);
                }
            }
            let marker = if first_visible { '›' } else { '┃' };
            buf[(x, y)].set_char(marker).set_style(rail_style);
            first_visible = false;
        }
    }
}
