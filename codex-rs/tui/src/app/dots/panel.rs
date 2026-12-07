//! Paint the active reply reader between the room and its existing composer.
//! Editing keeps the composer and its cursor visible even when the room no longer fits.
use super::*;
use crate::dot::ReplyFocus;
use crate::pager_overlay::DotPanel;
use crossterm::event::MouseButton;

impl App {
    pub(super) fn paint_dot_replies(
        &mut self,
        frame: &mut Frame<'_>,
        prepared: &PreparedConversation,
    ) -> Option<PaintedConversation> {
        let Some(Overlay::Transcript(reader)) = &mut self.overlay else {
            return None;
        };
        if !reader.is_dot_exchange() {
            return None;
        }
        let area = prepared.area;
        let width = prepared.transcript_width;
        let editing = reader.dot_composer_focused();
        // Keep a message and its navigation hint above a growing draft in short terminals.
        let reserve = if editing { 3.min(area.height / 3) } else { 0 };
        let limit = side_pane::composer_height_limit(area.height).min(area.height - reserve);
        let thread_view = self.thread_views.current_mut();
        let bottom = thread_view
            .chat_widget
            .bottom_pane_renderable(ComposerRenderOptions {
                unfocused: !editing,
                dot_reply_panel: true,
                max_height: Some(limit),
                overlay_top: area.top(),
                command_popup_placement: if editing {
                    CommandPopupPlacement::Overlay
                } else {
                    CommandPopupPlacement::Hidden
                },
                ..Default::default()
            });
        let height = bottom.desired_height(area.width).min(area.height - reserve);
        let available = area.height - height;
        let first_image = frame.image_placements.len();
        reader.dot_view().image_protocol = thread_view.transcript_view.image_protocol;
        reader.dot_view().cell_size = thread_view.transcript_view.cell_size;
        let mut painted = PaintedConversation::default();
        let mut panel = DotPanel::default();
        let body = if let Some(height) = reader.reply_panel_height(width, available) {
            let room = Rect::new(area.x, area.y, width, available - height);
            let replies = Rect::new(area.x, room.bottom(), area.width, height);
            panel.room = Rect {
                width: area.width,
                ..room
            };
            thread_view.transcript_view.render_dot_background(
                room,
                frame.buffer,
                &thread_view.transcript_cells,
            );
            if thread_view.chat_widget.no_modal_or_popup_active() {
                frame
                    .image_placements
                    .extend(thread_view.transcript_view.image_placements());
            }
            let divider = Rect::new(area.x, replies.top(), width, /*height*/ 1);
            ratatui::text::Span::from("─".repeat(usize::from(width)))
                .dim()
                .render(divider, frame.buffer);
            Rect::new(area.x, divider.bottom(), width, height - 1)
        } else {
            // Leaving the room unpainted retains its viewport anchor for the next split.
            if editing {
                Rect::new(area.x, area.y, width, available)
            } else {
                area
            }
        };
        painted.delayed_frames[2] = reader.paint(frame, body);
        panel.replies = Rect {
            width: area.width,
            ..body
        };
        if !panel.room.is_empty() || editing {
            let composer = Rect::new(area.x, body.bottom(), area.width, height);
            let reader_cursor = frame.cursor_position;
            bottom.render(composer, frame.buffer);
            prepared.paint_foreground(
                frame,
                &thread_view.chat_widget,
                reader.dot_view(),
                &bottom,
                composer,
            );
            if !editing {
                frame.cursor_position = reader_cursor;
            }
            painted.bottom_area = composer;
            panel.composer = composer;
        } else if thread_view.chat_widget.no_modal_or_popup_active() {
            frame
                .image_placements
                .extend(reader.dot_view().image_placements());
        }
        reader.dot_panel = panel;
        painted.image_range = first_image..frame.image_placements.len();
        Some(painted)
    }

    /// The room dismisses replies. The composer and reader share a draft and exchange focus.
    pub(in crate::app) fn handle_dot_panel_pointer(
        &mut self,
        tui: &mut tui::Tui,
        event: &TuiEvent,
    ) -> bool {
        let TuiEvent::Mouse(mouse) = event else {
            return false;
        };
        if self.threads.dots.dismiss_press {
            match mouse.kind {
                MouseEventKind::Drag(MouseButton::Left) => return true,
                MouseEventKind::Up(MouseButton::Left) => {
                    return std::mem::take(&mut self.threads.dots.dismiss_press);
                }
                MouseEventKind::Down(_) => self.threads.dots.dismiss_press = false,
                _ => {}
            }
        }
        let Some(Overlay::Transcript(reader)) = &mut self.overlay else {
            return false;
        };
        if !reader.is_dot_exchange() || self.thread_views.current().chat_widget.has_active_modal() {
            return false;
        }
        let panel = reader.dot_panel;
        let position = (mouse.column, mouse.row).into();
        let press =
            mouse.kind == MouseEventKind::Down(MouseButton::Left) && mouse.modifiers.is_empty();
        if press && panel.composer.contains(position) {
            reader.dot_view().reply_focus = Some(ReplyFocus::Composer);
            tui.frame_requester().schedule_frame();
        }
        let editing = reader.dot_composer_focused();
        if editing
            && (panel.composer.contains(position)
                || matches!(mouse.kind, MouseEventKind::Drag(_) | MouseEventKind::Up(_)))
        {
            let composer_ready = self.chat_widget.prepare_composer_mouse(*mouse);
            if composer_ready && self.copy_composer_selection(tui, event) {
                return true;
            }
            if composer_ready && self.chat_widget.handle_composer_mouse(*mouse) {
                self.handle_composer_selection_release(tui, *mouse);
                tui.frame_requester().schedule_frame();
            } else {
                self.start_right_click_paste(tui, *mouse, ClipboardPasteContext::Composer);
            }
            return true;
        }
        if press
            && self
                .thread_views
                .current()
                .chat_widget
                .no_modal_or_popup_active()
            && (panel.room.contains(position) || (editing && panel.replies.contains(position)))
        {
            if editing {
                self.thread_views
                    .current_mut()
                    .chat_widget
                    .flush_pending_composer_input();
                reader.dot_view().reply_focus = Some(ReplyFocus::Messages);
                reader.focus_dot_message_at(position);
            }
            if panel.room.contains(position) {
                self.close_transcript_overlay(tui);
            }
            // The press changed the layout. Don't activate a link underneath its release.
            self.threads.dots.dismiss_press = true;
            tui.frame_requester().schedule_frame();
            return true;
        }
        matches!(
            mouse.kind,
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
        ) && (panel.room.contains(position) || panel.composer.contains(position))
    }
}
