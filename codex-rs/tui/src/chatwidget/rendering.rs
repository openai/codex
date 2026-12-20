//! Shared composer and live-history composition for inline and owned transcript surfaces.

use super::read_only::BlockedThreadView;
use super::transcript::ActiveCellLayoutCache;
use super::transcript::ActiveCellLayoutCacheKey;
use super::*;
use crate::keymap::KeymapContext;
use crate::line_truncation::span_width;
use crate::line_truncation::truncate_line_with_ellipsis_if_overflow;
use crate::render::RectExt;
use crate::terminal_hyperlinks::HyperlinkParagraph;
use crate::wrapping::RtOptions;
use crate::wrapping::adaptive_wrap_lines;
use crate::wrapping::word_wrap_lines;
use ratatui::buffer::CellWidth;
use ratatui::text::Span;
use ratatui::widgets::Block;
use std::cell::Cell;

struct NewBackendControl<'a>(Line<'a>, Option<(usize, String)>);

impl Renderable for NewBackendControl<'_> {
    fn render(&self, area: Rect, buf: &mut Buffer) {
        let mut line = self.0.clone();
        if let Some((index, environment)) = &self.1 {
            let reserved: usize = line.iter().map(span_width).sum();
            let environment = truncate_line_with_ellipsis_if_overflow(
                Line::from(environment.clone()),
                usize::from(area.width).saturating_sub(reserved),
            );
            line.spans.splice(*index..*index, environment.spans);
        }
        Widget::render(line, area, buf);
    }

    fn desired_height(&self, _width: u16) -> u16 {
        1
    }
}

struct BlockedThreadNotice<'a> {
    widget: &'a ChatWidget,
    view: BlockedThreadView<'a>,
}

impl Renderable for BlockedThreadNotice<'_> {
    fn render(&self, area: Rect, buf: &mut Buffer) {
        let card_lines = self.card_lines(area.width.saturating_sub(/*rhs*/ 4));
        let card_height = (card_lines.len() as u16).saturating_add(/*rhs*/ 2);
        let card = Rect::new(area.x, area.y, area.width, card_height.min(area.height));
        Widget::render(
            Block::default().style(crate::style::user_message_style()),
            card,
            buf,
        );
        let content = card.inset(Insets::tlbr(
            /*top*/ 1, /*left*/ 2, /*bottom*/ 1, /*right*/ 2,
        ));
        Renderable::render(&Paragraph::new(card_lines), content, buf);
        let footer_y = card.bottom();
        if footer_y < area.bottom() {
            let footer = Rect::new(
                area.x.saturating_add(/*rhs*/ 2),
                footer_y,
                area.width.saturating_sub(/*rhs*/ 2),
                area.bottom().saturating_sub(footer_y),
            );
            Renderable::render(
                &Paragraph::new(self.footer_lines(footer.width)),
                footer,
                buf,
            );
        }
    }

    fn desired_height(&self, width: u16) -> u16 {
        (self.card_lines(width.saturating_sub(/*rhs*/ 4)).len() as u16)
            .saturating_add(/*rhs*/ 2)
            .saturating_add(self.footer_lines(width.saturating_sub(/*rhs*/ 2)).len() as u16)
    }
}

impl BlockedThreadNotice<'_> {
    fn card_lines(&self, width: u16) -> Vec<Line<'static>> {
        match self.view {
            BlockedThreadView::ProviderError(error) => {
                let title = if self.can_continue()
                    && matches!(
                        error,
                        codex_app_server_protocol::ModelProviderError::ModelProviderMismatch { .. }
                    ) {
                    "Continue in a new chat"
                } else {
                    error.title()
                };
                let mut lines = word_wrap_lines(
                    &[Line::from(vec!["🔒  ".into(), title.bold()])],
                    usize::from(width),
                );
                let mut description =
                    vec![Line::from(self.widget.provider_error_message(error).dim())];
                if let Some(remote) = self
                    .widget
                    .remote_connection
                    .as_ref()
                    .filter(|remote| !remote.is_local_daemon)
                {
                    description.push(Line::from(
                        format!("Configuration on {}", remote.address).dim(),
                    ));
                }
                lines.extend(adaptive_wrap_lines(
                    &description,
                    RtOptions::new(usize::from(width))
                        .initial_indent("    ".into())
                        .subsequent_indent("    ".into()),
                ));
                lines
            }
            BlockedThreadView::ReadOnly(reason) => Self::read_only_card_lines(reason, width),
        }
    }

    fn read_only_card_lines(reason: ReadOnlyThread, width: u16) -> Vec<Line<'static>> {
        let (prefix, title, indent) = match reason {
            ReadOnlyThread::ExternalWriter => {
                ("🔒  ", "This conversation is open in another app", "    ")
            }
            ReadOnlyThread::Unarchived => ("", "This thread was unarchived", ""),
            ReadOnlyThread::Archived => ("", "This thread was archived", ""),
        };
        let title: Line<'static> = vec![prefix.into(), title.bold()].into();
        let (key, action) = reason.action();
        let retry: Line<'static> = vec![
            Span::styled(key, crate::style::accent_style()),
            format!(" to {action}").into(),
        ]
        .into();
        let mut lines = word_wrap_lines(&[title], usize::from(width));
        if lines.len() == 1 && lines[0].width() + retry.width() + 2 <= usize::from(width) {
            let gap = usize::from(width) - lines[0].width() - retry.width();
            lines[0].spans.push(" ".repeat(gap).into());
            lines[0].spans.extend(retry.spans);
        } else {
            lines.push(retry);
        }
        lines.extend(word_wrap_lines(
            &[Line::from(reason.message().dim())],
            RtOptions::new(usize::from(width))
                .initial_indent(indent.into())
                .subsequent_indent(indent.into()),
        ));
        lines
    }

    fn can_continue(&self) -> bool {
        self.widget.thread_id.is_some() && self.widget.current_rollout_path.is_some()
    }

    fn footer_lines(&self, width: u16) -> Vec<Line<'static>> {
        let mut items = Vec::new();
        match self.view {
            BlockedThreadView::ProviderError(_) => {
                if self.can_continue() {
                    items.push(("c".to_string(), "continue in new chat".to_string()));
                }
                items.push(("n".to_string(), "start fresh".to_string()));
            }
            BlockedThreadView::ReadOnly(reason) => {
                let (key, action) = reason.action();
                items.push((key.to_string(), action.to_string()));
                if reason == ReadOnlyThread::ExternalWriter {
                    items.push(("f".to_string(), "fork".to_string()));
                }
            }
        }
        let escape = crate::key_hint::plain(KeyCode::Esc).display_label();
        let left = self
            .widget
            .blocked_thread_command_center_key()
            .map(|key| key.display_label());
        let command_center_key = match self.view {
            BlockedThreadView::ReadOnly(_) => {
                Some(left.map_or_else(|| escape.clone(), |left| format!("{left}/{escape}")))
            }
            BlockedThreadView::ProviderError(_) => left,
        };
        if let Some(key) = command_center_key {
            items.push((key, "command center".to_string()));
        }
        match self.view {
            BlockedThreadView::ProviderError(_) => items.push((escape, "other chats".to_string())),
            BlockedThreadView::ReadOnly(_) => {
                let quit_keys = [
                    crate::key_hint::ctrl(KeyCode::Char('c')).display_label(),
                    crate::key_hint::plain(KeyCode::Char('q')).display_label(),
                ];
                items.push((quit_keys.join("/"), "exit".to_string()));
                if let Some(hint) = self.widget.bottom_pane.transcript_shortcut_hint() {
                    items.push((hint.display_label(), "transcript".to_string()));
                }
            }
        }
        let (leading, separator) = match self.view {
            BlockedThreadView::ProviderError(_) => ("", " · "),
            BlockedThreadView::ReadOnly(_) => (" ", "   "),
        };
        let mut spans = vec![leading.into()];
        for (index, (key, label)) in items.into_iter().enumerate() {
            if index > 0 {
                spans.push(separator.into());
            }
            spans.extend(crate::key_hint::key_label_spans(&key));
            spans.push(format!(" {label}").into());
        }
        word_wrap_lines(
            &[Line::from(spans).style(crate::style::footer_hint_label_style())],
            usize::from(width),
        )
    }
}

impl ChatWidget {
    /// Leave temporary hints and clickable warnings visible.
    pub(crate) fn link_preview_area(&self, mut row: Rect) -> Option<Rect> {
        if let Some(warning) = self.bottom_pane.warning_notice_area()
            && row.intersects(warning)
        {
            row.width = warning.x.saturating_sub(row.x).saturating_sub(1);
        }
        self.bottom_pane.can_preview_link().then_some(row)
    }

    pub(crate) fn prepare_composer_images(
        &mut self,
        protocol: Option<crate::pets::ImageProtocol>,
        cell_size: Option<(u32, u32)>,
        frames: &crate::tui::FrameRequester,
    ) {
        self.composer_images = protocol
            .filter(|_| {
                !self.bottom_pane.composer_local_images().is_empty()
                    && self.no_modal_or_popup_active()
            })
            .and_then(|protocol| {
                crate::transcript_image::composer::ComposerImages::for_terminal(
                    protocol,
                    cell_size,
                    self.composer_images.take(),
                    frames,
                )
            });
    }

    pub(crate) fn as_renderable(&self) -> RenderableItem<'_> {
        self.as_renderable_with_options(
            crate::bottom_pane::ComposerRenderOptions::default(),
            /*backdrop_right_inset*/ 0,
            std::iter::empty(),
        )
    }

    pub(crate) fn as_renderable_with_options<'a>(
        &'a self,
        options: crate::bottom_pane::ComposerRenderOptions<'a>,
        backdrop_right_inset: u16,
        live_mcp_rows: impl Iterator<Item = &'a dyn HistoryCell>,
    ) -> RenderableItem<'a> {
        let mut backdrop = self.as_backdrop_renderable(options, live_mcp_rows);
        if backdrop_right_inset > 0 {
            backdrop = backdrop.inset(Insets::tlbr(
                /*top*/ 0,
                /*left*/ 0,
                /*bottom*/ 0,
                backdrop_right_inset,
            ));
        }
        match self.centered_dialog() {
            Some(dialog) => RenderableItem::Owned(Box::new(crate::bottom_pane::DialogOverlay {
                backdrop,
                dialog,
            })),
            None => backdrop,
        }
    }

    pub(crate) fn centered_dialog(&self) -> Option<crate::bottom_pane::CenteredView<'_>> {
        self.bottom_pane.centered_dialog()
    }

    /// Terminal.app positions uncommitted IME text at the cursor even when it's
    /// hidden. If the text wraps on the last row, the screen can scroll while
    /// our buffer stays put. Even a status-only redraw moves the cursor, so
    /// park it on a blank row above the footer after each draw. Compact approvals
    /// can omit all spacers, so use trailing space after the header in that case.
    pub(crate) fn park_approval_cursor(
        &self,
        frame: &mut crate::custom_terminal::Frame<'_>,
        area: Rect,
    ) {
        if area.width < 3
            || area.height < 2
            || !self
                .bottom_pane
                .keymap_contexts()
                .contains(KeymapContext::Approval)
        {
            return;
        }
        for y in (area.top()..area.bottom() - 1).rev() {
            let last = (area.left()..area.right()).rfind(|&x| frame.buffer[(x, y)].symbol() != " ");
            let x = match last {
                None => area.left() + 1,
                Some(x) if y == area.top() => x.saturating_add(frame.buffer[(x, y)].cell_width()),
                Some(_) => continue,
            };
            if x < area.right() - 1 {
                frame.hidden_cursor_position = Some((x, y).into());
            }
            break;
        }
    }

    fn as_backdrop_renderable<'a>(
        &'a self,
        options: crate::bottom_pane::ComposerRenderOptions<'a>,
        live_mcp_rows: impl Iterator<Item = &'a dyn HistoryCell>,
    ) -> RenderableItem<'a> {
        if self
            .bottom_pane
            .selected_index_for_active_view(crate::app::AGENTS_OVERVIEW_VIEW_ID)
            .is_some()
            || (self.bottom_pane.has_centered_view()
                && self
                    .bottom_pane
                    .selected_index_for_present_view(crate::app::AGENTS_OVERVIEW_VIEW_ID)
                    .is_some())
        {
            return self.bottom_pane_renderable(options);
        }

        let active_cell_right_reserve = self.ambient_pet_wrap_reserved_cols();
        let mut flex = FlexRenderable::new();
        for cell in live_mcp_rows.chain(self.transcript.active_cell.as_deref()) {
            let row = TranscriptAreaRenderable {
                bidi_layout: self.bidi_layout,
                child: cell,
                // The initial header becomes the first history cell, which has no leading separator.
                top: if cell.as_any().is::<history_cell::SessionHeaderHistoryCell>() {
                    0
                } else {
                    1
                },
                right: active_cell_right_reserve,
                // Externally backed transcript cells can also change viewport height without an
                // active-cell revision. Spinner cells remain safe because their indicator width
                // is stable and their display lines are still rebuilt on every frame.
                persistent_layout: cell.has_stable_transcript_height().then_some(
                    PersistentActiveCellLayout {
                        cache: &self.transcript.active_cell_layout,
                        cell_identity: cell as *const dyn HistoryCell as *const () as usize,
                        revision: self.transcript.active_cell_revision,
                        render_mode: self.history_render_mode(),
                    },
                ),
            };
            flex.push(/*flex*/ 1, RenderableItem::Owned(Box::new(row)));
        }
        for cell in self.live_auxiliary_cells() {
            flex.push(
                /*flex*/ 1,
                RenderableItem::Owned(Box::new(TranscriptAreaRenderable {
                    bidi_layout: self.bidi_layout,
                    child: cell,
                    top: 1,
                    right: active_cell_right_reserve,
                    persistent_layout: None,
                })),
            );
        }
        flex.push(
            /*flex*/ 0,
            self.bottom_pane_renderable(options).inset(Insets::tlbr(
                /*top*/ 1, /*left*/ 0, /*bottom*/ 0, /*right*/ 0,
            )),
        );
        RenderableItem::Owned(Box::new(flex))
    }

    /// Returns the composer, footer, and active modal without the live transcript above it.
    ///
    /// Both transcript surfaces use this composition so read-only notices and cursor placement
    /// remain consistent. Owned transcripts reserve their shared hint row above the composer.
    pub(crate) fn bottom_pane_renderable<'a>(
        &'a self,
        options: crate::bottom_pane::ComposerRenderOptions<'a>,
    ) -> RenderableItem<'a> {
        if let Some(opening) = &self.opening_dot
            && self.no_modal_or_popup_active()
        {
            let mode = crate::motion::MotionMode::from_animations_enabled(
                self.local_settings.tui.animations && self.local_settings.tui.effects.progress,
            );
            let glyph =
                crate::motion::loading_glyph(opening.started_at, mode, &self.frame_requester);
            let name = opening.display_name.as_deref().unwrap_or_default();
            let name = history_cell::sanitize_user_text(name.into()).replace(['\n', '\t'], " ");
            let name = name.trim();
            let name = if name.is_empty() { "your Dot" } else { name };
            let mut column = FlexRenderable::new();
            column.push(
                /*flex*/ 1,
                RenderableItem::Owned(Box::new(Paragraph::new(Line::from(vec![
                    format!("  {glyph} Summoning {name}…").into(),
                    "  Esc to cancel".dim(),
                ])))),
            );
            column.push(/*flex*/ 0, self.composer_pane_renderable(options));
            return RenderableItem::Owned(Box::new(column));
        }
        if let Some(indicator) = &self.dot_typing
            && self.no_modal_or_popup_active()
        {
            let mut column = FlexRenderable::new();
            column.push(/*flex*/ 0, RenderableItem::Borrowed(indicator));
            column.push(/*flex*/ 0, self.composer_pane_renderable(options));
            return RenderableItem::Owned(Box::new(column));
        }
        self.composer_pane_renderable(options)
    }

    fn composer_pane_renderable<'a>(
        &'a self,
        mut options: crate::bottom_pane::ComposerRenderOptions<'a>,
    ) -> RenderableItem<'a> {
        if self.fork_in_progress
            && (self.thread_params_mode != crate::ThreadParamsMode::Cloud
                || self.is_read_only_view())
        {
            RenderableItem::Owned(Box::new(
                Paragraph::new("Forking conversation…".dim()).inset(Insets::tlbr(
                    /*top*/ 1, /*left*/ 2, /*bottom*/ 1, /*right*/ 2,
                )),
            ))
        } else if let Some(view) = self.blocked_thread_view()
            && !self.bottom_pane.has_active_view()
        {
            RenderableItem::Owned(Box::new(BlockedThreadNotice { widget: self, view }))
        } else {
            let right_reserve = if self
                .bottom_pane
                .selected_index_for_active_view(crate::app::AGENTS_OVERVIEW_VIEW_ID)
                .is_some()
            {
                0
            } else {
                self.ambient_pet_wrap_reserved_cols()
            };
            options.hide_questions = !self.can_show_question_editor();
            options.rendered_selection = Some(&self.rendered_selection);
            options.image_previews = self.composer_images.as_ref();
            if self.turn_lifecycle.agent_turn_running
                && !self.statusline_disconnected
                && self.bottom_pane.status_widget().is_none()
                && self.input_queue.pending_steers.is_empty()
                && (self.stream_controller.is_some() || self.plan_stream_controller.is_some())
            {
                options.stream_interrupt_key = self
                    .bottom_pane
                    .keymap()
                    .primary_hint(KeymapContext::Chat, "interrupt_turn");
            }
            options.warning_count = self.warning_display_state.count;
            options.textarea_right_reserve = right_reserve;
            if let Some(pet) = &self.ambient_pet
                && pet.image_protocol() == Some(crate::pets::ImageProtocol::Sixel)
                && self.bottom_pane.no_modal_or_popup_active()
            {
                options.surface_right_reserve =
                    right_reserve.saturating_sub(AMBIENT_PET_WRAP_GAP_COLUMNS);
            }
            options.separate_status_line = options.command_popup_placement
                != crate::bottom_pane::CommandPopupPlacement::AboveComposer;
            if options.dot_reply_panel && self.dot_reply.is_some() {
                options.max_height = options.max_height.map(|rows| rows.saturating_sub(2).max(3));
            }
            if let Some(questions) = self.bottom_pane.questions.as_ref().filter(|q| q.expanded) {
                questions
                    .queue_on_submit
                    .set(self.should_queue_question_answer());
            }
            let bottom_pane = self.bottom_pane.backdrop_with_options(options);
            let above_composer = if self.quick_dial_menu && !options.floating_shortcuts {
                RenderableItem::Owned(Box::new(self.quick_dial_hud()))
            } else if let Some(target) = &self.dot_reply {
                RenderableItem::Owned(Box::new(crate::dot::ComposerQuote {
                    target,
                    show_cancel: !options.dot_reply_panel,
                }))
            } else if let Some((cycle, environment)) = self.visible_new_backend_control() {
                let mut spans = vec!["  ".into(), cycle.unwrap_or("Cloud").into()];
                let keymap = self.bottom_pane.keymap();
                if cycle.is_some()
                    && let Some(key) = keymap.primary_hint(KeymapContext::Global, "change_host")
                {
                    spans.extend(["  ".into(), key.into(), " cycle".dim()]);
                }
                let environment = environment.map(|name| {
                    spans.push(" - ".dim());
                    let index = spans.len();
                    if let Some(key) =
                        keymap.primary_hint(KeymapContext::Global, "choose_cloud_environment")
                    {
                        spans.extend(["  ".into(), key.into(), " change".dim()]);
                    }
                    (index, name.to_owned())
                });
                RenderableItem::Owned(Box::new(NewBackendControl(Line::from(spans), environment)))
            } else {
                return bottom_pane;
            };
            let mut column = FlexRenderable::new();
            column.push(/*flex*/ 1, above_composer);
            column.push(/*flex*/ 0, bottom_pane);
            RenderableItem::Owned(Box::new(column))
        }
    }

    /// Returns compact live-history lines using the current rich or raw presentation.
    #[cfg(test)]
    pub(crate) fn active_cell_display_hyperlink_lines(
        &self,
        width: u16,
    ) -> Option<Vec<HyperlinkLine>> {
        self.active_cell_hyperlink_lines_with(width, |cell, width| {
            cell.display_hyperlink_lines_for_mode(width, self.history_render_mode())
        })
    }

    pub(super) fn live_auxiliary_cells(&self) -> impl Iterator<Item = &dyn HistoryCell> {
        let hints = self
            .transcript
            .getting_started
            .iter()
            .chain(self.pending_rate_limit_reset_hint())
            .map(|cell| cell as &dyn HistoryCell);
        self.realtime_conversation
            .pending_history_cells
            .iter()
            .chain(self.realtime_conversation.live_transcript_cells())
            .map(AsRef::as_ref)
            .chain(hints)
    }

    /// Combines the same live cells for compact and detailed transcript rendering.
    pub(super) fn active_cell_hyperlink_lines_with(
        &self,
        width: u16,
        render_cell: impl Fn(&dyn HistoryCell, u16) -> Vec<HyperlinkLine>,
    ) -> Option<Vec<HyperlinkLine>> {
        let cells = self
            .transcript
            .active_cell
            .as_deref()
            .into_iter()
            .chain(self.live_auxiliary_cells());
        let mut lines = Vec::new();
        for cell in cells {
            let cell_lines = render_cell(cell, width);
            if !cell_lines.is_empty() && !lines.is_empty() {
                lines.push(HyperlinkLine::from(""));
            }
            lines.extend(cell_lines);
        }
        (!lines.is_empty()).then_some(lines)
    }

    /// Discard offscreen renders. Only a successful terminal draw changes key routing.
    pub(crate) fn begin_steer_hint_draw(&self) {
        self.bottom_pane.take_painted_steer_hint();
    }

    pub(crate) fn finish_steer_hint_draw(&mut self) {
        self.turn_lifecycle.steer_hint =
            if self.bottom_pane.take_painted_steer_hint() && self.no_modal_or_popup_active() {
                SteerHint::Pending
            } else {
                SteerHint::Hidden
            };
    }

    pub(crate) fn note_rendered_width(&self, width: u16) {
        self.last_rendered_width.set(Some(width));
    }
}

struct TranscriptAreaRenderable<'a> {
    bidi_layout: bool,
    child: &'a dyn HistoryCell,
    top: u16,
    right: u16,
    persistent_layout: Option<PersistentActiveCellLayout<'a>>,
}

struct PersistentActiveCellLayout<'a> {
    cache: &'a Cell<Option<ActiveCellLayoutCache>>,
    cell_identity: usize,
    revision: u64,
    render_mode: HistoryRenderMode,
}

impl Renderable for TranscriptAreaRenderable<'_> {
    fn render(&self, area: Rect, buf: &mut Buffer) {
        let area = self.child_area(area);
        let mut lines = self.child.display_hyperlink_lines(area.width);
        if self.bidi_layout {
            crate::terminal_hyperlinks::bidi::paint_rows(&mut lines, usize::from(area.width));
        }
        let paragraph = HyperlinkParagraph::new(&lines, Style::default());
        let y = if area.height == 0 {
            0
        } else {
            let rendered_height = if let Some((cache, mut layout)) = self.layout(area.width) {
                if let Some(height) = layout.rendered_height {
                    height
                } else {
                    let height = paragraph.line_count(area.width);
                    layout.rendered_height = Some(height);
                    cache.set(Some(layout));
                    height
                }
            } else {
                paragraph.line_count(area.width)
            };
            let overflow = rendered_height.saturating_sub(usize::from(area.height));
            u16::try_from(overflow).unwrap_or(u16::MAX)
        };
        Clear.render(area, buf);
        paragraph.scroll(y).render(area, buf);
    }

    fn desired_height(&self, width: u16) -> u16 {
        let child_width = width.saturating_sub(self.right).max(1);
        let desired_height = if let Some((cache, mut layout)) = self.layout(child_width) {
            if let Some(height) = layout.desired_height {
                height
            } else {
                let height = HistoryCell::desired_height(self.child, child_width);
                layout.desired_height = Some(height);
                cache.set(Some(layout));
                height
            }
        } else {
            HistoryCell::desired_height(self.child, child_width)
        };
        desired_height + self.top
    }
}

impl TranscriptAreaRenderable<'_> {
    fn layout(
        &self,
        width: u16,
    ) -> Option<(&Cell<Option<ActiveCellLayoutCache>>, ActiveCellLayoutCache)> {
        let persistent = self.persistent_layout.as_ref()?;
        let key = ActiveCellLayoutCacheKey {
            cell_identity: persistent.cell_identity,
            revision: persistent.revision,
            width,
            render_mode: persistent.render_mode,
            syntax_theme_revision: crate::render::highlight::syntax_theme_revision(),
        };
        let layout = persistent
            .cache
            .get()
            .filter(|layout| layout.key == key)
            .unwrap_or(ActiveCellLayoutCache {
                key,
                desired_height: None,
                rendered_height: None,
            });
        Some((persistent.cache, layout))
    }

    fn child_area(&self, area: Rect) -> Rect {
        let y = area.y.saturating_add(self.top);
        let height = area.height.saturating_sub(self.top);
        Rect::new(
            area.x,
            y,
            area.width.saturating_sub(self.right).max(1),
            height,
        )
    }
}

#[cfg(test)]
#[path = "rendering_tests.rs"]
mod tests;

impl Renderable for ChatWidget {
    fn render(&self, area: Rect, buf: &mut Buffer) {
        self.as_renderable().render(area, buf);
        self.note_rendered_width(area.width);
    }

    fn desired_height(&self, width: u16) -> u16 {
        self.as_renderable().desired_height(width)
    }

    fn cursor_pos(&self, area: Rect) -> Option<(u16, u16)> {
        self.as_renderable().cursor_pos(area)
    }

    fn cursor_style(&self, area: Rect) -> crossterm::cursor::SetCursorStyle {
        self.as_renderable().cursor_style(area)
    }
}
