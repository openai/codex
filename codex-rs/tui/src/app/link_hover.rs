//! Match pointer feedback and destination previews to the last painted click targets.
//! Recheck on repaint so scrolling and live output cannot leave hover on stale content.
//! Keep passive link drags with their original view.

use codex_protocol::ThreadId;
use crossterm::event::KeyModifiers;
use crossterm::event::MouseButton::Left;
use crossterm::event::MouseEvent;
use crossterm::event::MouseEventKind::Drag;
use crossterm::event::MouseEventKind::Moved;
use crossterm::event::MouseEventKind::ScrollDown;
use crossterm::event::MouseEventKind::ScrollUp;
use crossterm::event::MouseEventKind::Up;
use ratatui::buffer::Buffer;
use ratatui::buffer::CellDiffOption;
use ratatui::buffer::CellWidth;
use ratatui::layout::Position;
use ratatui::layout::Rect;
use ratatui::style::Modifier;
use ratatui::widgets::Clear;
use ratatui::widgets::Widget;

use super::App;
use super::sidebar::SidebarLayout;
use super::thread_views::ThreadView;
use crate::app_event::AppEvent;
use crate::app_server_session::AppServerSession;
use crate::custom_terminal::Frame;
use crate::custom_terminal::osc8_hyperlink_parts;
use crate::line_truncation::line_width;
use crate::line_truncation::truncate_line_with_ellipsis_if_overflow;
use crate::terminal_hyperlinks::ReaderLink;
use crate::transcript_view::TranscriptView;
use crate::transcript_view::ViewAction;
use crate::tui::PointerShape;
use crate::tui::Tui;
use crate::tui::TuiEvent;

impl App {
    pub(super) fn observe_pointer(&self, tui: &mut Tui, event: &TuiEvent) {
        let previous = tui.link_hover.mouse;
        let previous_position = tui.link_hover.position();
        tui.link_hover.observe(event);
        let current = tui.link_hover.mouse;
        if previous == current {
            return;
        }
        let current_position = tui.link_hover.position();
        let buffer = tui.terminal.previous_buffer();
        if self.hovered_sidebar_target(previous_position)
            != self.hovered_sidebar_target(current_position)
            || self.hover_target_areas(self.hover_pointer(tui, previous), buffer)
                != self.hover_target_areas(self.hover_pointer(tui, current), buffer)
        {
            tui.frame_requester().schedule_frame();
        }
    }

    pub(super) fn hover_pointer(&self, tui: &Tui, mouse: Option<MouseEvent>) -> Option<MouseEvent> {
        mouse.filter(|mouse| {
            tui.is_owned_screen()
                && self.overlay.is_none()
                && !tui.shortcut_hud_contains(*mouse)
                && self.pane_resize.is_none()
                && self.sidebar().is_none_or(|pane| pane.close.is_none())
        })
    }

    pub(super) fn hover_target_areas(
        &self,
        mouse: Option<MouseEvent>,
        buf: &Buffer,
    ) -> Option<(Vec<Rect>, Option<ReaderLink>)> {
        let mouse = mouse?;
        let point = Position::new(mouse.column, mouse.row);
        if !buf.area.contains(point) {
            return None;
        }
        let passive = self
            .conversation_frame
            .side_pane()
            .is_some_and(|panes| panes.passive.contains(point))
            || self.conversation_frame.panel_covers_transcript();
        let ordinary_input = self.chat_widget.no_modal_or_popup_active();
        if !passive {
            // Inline approvals allow disclosure in the transcript above the prompt.
            if mouse.modifiers.is_empty()
                && (ordinary_input
                    || (self.chat_widget.has_active_modal()
                        && self.chat_widget.centered_dialog().is_none()))
                && let Some(area) = self.transcript_view.disclosure_hover_area(point)
            {
                return Some((vec![area], None));
            }
            if let Some(area) = self.chat_widget.warning_notice_at(point) {
                return Some((vec![area], None));
            }
        }
        if !ordinary_input {
            return None;
        }
        if !passive && self.chat_widget.status_line_area().contains(point) {
            let (area, url) = painted_link(buf, point)?;
            return Some((vec![area], Some(ReaderLink::External(url.to_owned()))));
        }
        if !passive && self.transcript_view.is_select_mode() {
            return None;
        }
        let view = self.link_view_at(mouse)?;
        if view.has_selection_range() {
            return None;
        }
        let destination = view.reader_link_at(point.x, point.y)?;
        Some((view.link_areas_at(point), Some(destination)))
    }

    pub(super) fn paint_hover(&self, mouse: MouseEvent, main: Rect, frame: &mut Frame<'_>) {
        let Some((areas, link)) = self.hover_target_areas(Some(mouse), frame.buffer) else {
            return;
        };
        let Some(destination) = link else {
            for area in areas {
                paint_hover_foreground(area, frame.buffer);
            }
            return;
        };
        TranscriptView::paint_link_hover(frame.buffer, &areas);

        let point = Position::new(mouse.column, mouse.row);
        if let ReaderLink::External(url) = &destination
            && painted_link(frame.buffer, point).is_none()
            && crate::thread_links::thread_id(url).is_none()
        {
            // Ordinary links can also lack a terminal marker. Only highlight reply controls.
            if matches!(ViewAction::from(destination), ViewAction::Dot(_)) {
                TranscriptView::highlight_link(frame.buffer, &areas);
            }
            return;
        }

        // Leave search, selection and prompt navigation in control of their hints.
        let selection = &self.chat_widget.rendered_selection;
        let view = self.link_view_at(mouse);
        if self.backtrack.overlay_preview_active
            || selection.borrow().view.has_active_interaction()
            || view.is_some_and(TranscriptView::has_active_interaction)
        {
            return;
        }
        // Use one row for the entire wrapped link, even as the mouse crosses lines.
        let row = |pane: Rect| {
            pane.rows().rev().take(2).find(|row| {
                !areas.iter().any(|part| row.intersects(*part))
                    && frame.cursor_position.is_none_or(|p| !row.contains(p))
            })
        };
        let main_footer = row(main)
            .filter(|_| !self.conversation_frame.panel_covers_transcript())
            .filter(|_| !self.transcript_view.has_active_interaction())
            .and_then(|row| self.chat_widget.link_preview_area(row));
        let preview = match &self.conversation_frame.sidebar {
            Some(SidebarLayout::Panel { sidebar, .. }) if sidebar.contains(point) => {
                // Only use empty space below the document. Other rows can contain
                // clickable links, file actions or feedback from those actions.
                let top = view.map_or(sidebar.bottom(), |view| view.remaining_area().y);
                sidebar
                    .rows()
                    .rev()
                    .take_while(|row| row.y >= top)
                    .find(|row| row.positions().all(|p| frame.buffer[p].symbol() == " "))
                    .or(main_footer)
            }
            Some(SidebarLayout::Chat(panes)) if panes.passive.contains(point) => row(Rect {
                width: self.local_settings.conversation_width(panes.passive.width),
                ..panes.passive
            }),
            _ => main_footer,
        };
        let Some(row) = preview else { return };
        Clear.render(row, frame.buffer);
        let area = crate::bottom_pane::inset_footer_hint_area(row);
        let width = usize::from(area.width);
        let mut label = destination.into_destination();
        if let Ok(url) = url::Url::parse(&label)
            && matches!(url.scheme(), "http" | "https")
        {
            // Skip userinfo. If even the origin would be clipped, keep the end of
            // the host and port. HTTP(S) hosts serialize as ASCII, including IDNs.
            let host = &url[url::Position::BeforeHost..url::Position::BeforePath];
            label = if url.scheme().len() + 3 + host.len() >= width {
                let start = host.len().saturating_sub(width.saturating_sub(1));
                format!("…{}", &host[start..])
            } else {
                format!("{}://{}", url.scheme(), &url[url::Position::BeforeHost..])
            };
        }
        let line = truncate_line_with_ellipsis_if_overflow(label.into(), width);
        let width = (line_width(&line) + 4).min(usize::from(row.width)) as u16;
        let mut style = crate::style::shortcut_hud_style();
        if style.bg.is_none() {
            style = style.reversed();
        }
        frame.buffer.set_style(Rect { width, ..row }, style);
        line.render(area, frame.buffer);
    }

    pub(super) fn transcript_link_at(&self, mouse: MouseEvent) -> Option<ReaderLink> {
        self.link_view_at(mouse)?
            .reader_link_at(mouse.column, mouse.row)
    }

    fn link_view_at(&self, mouse: MouseEvent) -> Option<&TranscriptView> {
        if !mouse.modifiers.is_empty()
            && !mouse
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::SUPER)
        {
            return None;
        }
        if let Some(area) = self.conversation_frame.panel_area()
            && area.contains((mouse.column, mouse.row).into())
            && let Some(pane) = self.sidebar()
        {
            return pane.visible_link_view();
        }
        let view = if let Some(panes) = self.conversation_frame.side_pane()
            && panes.passive.contains((mouse.column, mouse.row).into())
        {
            let passive = &self.view_for_thread(panes.passive_thread)?.transcript_view;
            if passive.is_select_mode() {
                return None;
            }
            passive
        } else {
            &self.transcript_view
        };
        Some(view)
    }

    pub(super) fn handle_passive_transcript_event(
        &mut self,
        tui: &mut Tui,
        server: &AppServerSession,
        id: ThreadId,
        event: &TuiEvent,
    ) -> bool {
        let agent_links = self.transcript_view.agent_links;
        let mouse_scroll_speed = self.transcript_view.mouse_scroll_speed;
        let copy_on_select = self.transcript_view.copy_on_select;
        let clear_selection = self.transcript_view.copy_on_select_clear_selection;
        let primary_selection = self.transcript_view.primary_selection;
        let Some(peer) = self.view_for_thread_mut(id) else {
            return false;
        };
        let view = &mut peer.transcript_view;
        let cells = &peer.transcript_cells;
        view.agent_links = agent_links;
        view.mouse_scroll_speed = mouse_scroll_speed;
        view.copy_on_select = copy_on_select;
        view.copy_on_select_clear_selection = clear_selection;
        view.primary_selection = primary_selection;
        let action = match event {
            TuiEvent::Mouse(mouse) => view.handle_mouse(*mouse, cells),
            TuiEvent::Key(key) if crate::text_selection::is_copy_key(*key) => view
                .handle_selection_key(*key, cells)
                .filter(|action| matches!(action, ViewAction::Copy(_))),
            _ => None,
        };
        let Some(action) = action else {
            return false;
        };
        let selected = matches!(event, TuiEvent::Mouse(mouse) if matches!(mouse.kind, Drag(Left) | Up(Left)))
            && view.has_selection_range();
        let copied = view.copy_action(
            tui,
            cells,
            &action,
            crate::clipboard_copy::CopyFormat::Markdown,
        );
        // A drag in the other chat takes ownership of the next copy shortcut.
        if selected {
            let current = self.thread_views.current_mut();
            current.transcript_view.end_select_mode();
            current.end_transcript_selection();
            current.chat_widget.clear_composer_selection();
        }
        if let Some((count, result)) = copied {
            self.transcript_view.show_copy_feedback(&result, count);
        } else if let ViewAction::OpenLink(url) = action {
            self.open_url_in_browser(url);
        } else if let ViewAction::OpenDocument(link) = action {
            self.open_transcript_link(tui, server, id, link);
        } else if let ViewAction::OpenAgent(agent) = action
            && let Some(backend) = agent_links
        {
            self.app_event_tx.send(AppEvent::OpenSidebarAgent {
                backend,
                source: id,
                agent,
            });
        }
        tui.frame_requester().schedule_frame();
        true
    }

    pub(super) fn continue_passive_link_drag(
        &mut self,
        tui: &mut Tui,
        server: &AppServerSession,
        event: &TuiEvent,
    ) -> color_eyre::eyre::Result<bool> {
        let Some((id, area)) = self.passive_link_drag else {
            return Ok(false);
        };
        if self.conversation_focus_available(tui) && !crate::tui::mouse_capture_disabled() {
            match event {
                TuiEvent::Draw => {
                    if self
                        .view_for_thread_mut(id)
                        .is_some_and(ThreadView::tick_transcript_selection)
                    {
                        tui.frame_requester()
                            .schedule_frame_in(crate::tui::TARGET_FRAME_INTERVAL);
                    }
                    return Ok(false);
                }
                TuiEvent::FocusGained => return Ok(false),
                TuiEvent::Mouse(mouse) if mouse.kind == Moved => return Ok(false),
                TuiEvent::Mouse(mouse)
                    if matches!(mouse.kind, Drag(Left) | Up(Left) | ScrollUp | ScrollDown) =>
                {
                    if !matches!(mouse.kind, ScrollUp | ScrollDown)
                        || !self
                            .view_for_thread(id)
                            .is_some_and(ThreadView::can_scroll_without_refresh)
                    {
                        self.refresh_owned_transcript(tui)?;
                    }
                    if self
                        .conversation_frame
                        .side_pane()
                        .is_some_and(|panes| panes.passive_thread == id && panes.passive == area)
                    {
                        self.handle_passive_transcript_event(tui, server, id, event);
                        if mouse.kind == Up(Left) {
                            self.passive_link_drag = None;
                        }
                        return Ok(true);
                    }
                }
                _ => {}
            }
        }
        self.passive_link_drag = None;
        if let Some(peer) = self.view_for_thread_mut(id) {
            peer.transcript_view.end_drag();
        }
        Ok(false)
    }

    pub(super) fn refresh_link_hover(&self, tui: &mut Tui) -> std::io::Result<()> {
        let viewport = tui.terminal.last_known_screen_size.into();
        let mut sidebar_divider = false;
        let shape = if tui
            .link_hover
            .mouse
            .is_some_and(|mouse| tui.shortcut_hud_contains(mouse))
            || !tui.is_owned_screen()
            || self.overlay.is_some()
        {
            PointerShape::Default
        } else if let Some(drag) = self.divider_drag {
            sidebar_divider = !drag.is_center();
            PointerShape::Resize
        } else if self.conversation_focus_available(tui)
            && tui.link_hover.mouse.is_some_and(|mouse| {
                self.conversation_frame
                    .divider_area()
                    .is_some_and(|area| area.contains((mouse.column, mouse.row).into()))
                    && self.divider_is_settled(tui, viewport)
            })
        {
            sidebar_divider = true;
            PointerShape::Resize
        } else if self
            .hover_pointer(tui, tui.link_hover.mouse)
            .is_some_and(|mouse| {
                self.center_divider_area(viewport)
                    .is_some_and(|area| area.contains((mouse.column, mouse.row).into()))
            })
        {
            PointerShape::Resize
        } else if self.chat_widget.no_modal_or_popup_active()
            && tui
                .link_hover
                .mouse
                .is_some_and(|mouse| self.transcript_link_at(mouse).is_some())
        {
            PointerShape::Link
        } else {
            PointerShape::Default
        };
        if sidebar_divider != tui.link_hover.sidebar_divider
            || (shape == PointerShape::Resize) != (tui.link_hover.shape == PointerShape::Resize)
        {
            tui.link_hover.sidebar_divider = sidebar_divider;
            tui.frame_requester().schedule_frame();
        }
        tui.link_hover.shape = shape;
        tui.set_pointer_shape(shape)
    }
}

/// Read a single visible link fragment from the OSC 8 markers attached by the renderer.
fn painted_link(buf: &Buffer, point: Position) -> Option<(Rect, &str)> {
    let mut column = buf.area.left();
    let mut start = column;
    let mut destination = None;
    let right = buf.area.right();
    while column < right {
        let cell = &buf[(column, point.y)];
        let link = if cell.diff_option == CellDiffOption::Skip {
            destination
        } else {
            osc8_hyperlink_parts(cell.symbol()).map(|(url, _)| url)
        };
        if link != destination {
            if column > point.x {
                break;
            }
            start = column;
            destination = link;
        }
        // A wide glyph carries the link on its first column only.
        column = column.saturating_add(cell.cell_width().max(1)).min(right);
    }
    destination.map(|url| (Rect::new(start, point.y, column - start, /*height*/ 1), url))
}

fn paint_hover_foreground(area: Rect, buf: &mut Buffer) {
    for point in area.intersection(buf.area).positions() {
        let cell = &mut buf[point];
        if !cell.modifier.contains(Modifier::REVERSED)
            && let Some(foreground) = crate::style::hover_foreground(cell.fg, cell.bg)
        {
            cell.set_fg(foreground);
        }
    }
}
