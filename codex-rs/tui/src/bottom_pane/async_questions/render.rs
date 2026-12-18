//! Lay out question text, choices, inline editing, and key hints within the available rows.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Stylize;
use ratatui::text::Line;
use ratatui::text::Span;
use ratatui::widgets::Paragraph;
use ratatui::widgets::Widget;

use crate::bottom_pane::questions::panel_hint;
use crate::bottom_pane::questions::question_accent;
use crate::bottom_pane::questions::question_surface;
use crate::bottom_pane::selection_popup_common::menu_surface_inset;
use crate::bottom_pane::selection_popup_common::menu_surface_padding_height;
use crate::render::renderable::Renderable;
use crate::terminal_hyperlinks::HyperlinkParagraph;

use super::AsyncQuestions;
use super::TIP_SEPARATOR;
use super::state::PageAction;
use crate::bottom_pane::request_user_input::render::truncate_line_word_boundary_with_ellipsis;
use crate::keymap::KeymapContext;

impl Renderable for AsyncQuestions {
    fn cursor_style(&self, area: Rect) -> crossterm::cursor::SetCursorStyle {
        self.composer.cursor_style(area)
    }
    fn desired_height(&self, width: u16) -> u16 {
        let width = menu_surface_inset(Rect::new(/*x*/ 0, /*y*/ 0, width, u16::MAX)).width;
        let answer_height = self.answer_height(width, &self.option_rows(width));
        let chrome = 2
            + self.footer_lines(width, /*option_tip*/ None).len() as u16
            + u16::from(self.unanswered_count() > 1)
            + menu_surface_padding_height();
        u16::try_from(self.wrapped_question_lines(width).len())
            .unwrap_or(u16::MAX)
            .saturating_add(answer_height)
            .saturating_add(chrome)
    }

    fn render(&self, area: Rect, buf: &mut Buffer) {
        ratatui::widgets::Clear.render(area, buf);
        let surface = question_surface();
        buf.set_style(area, surface);
        let content_area = menu_surface_inset(area);
        if content_area.is_empty() {
            self.option_viewport.take();
            return;
        }
        let sections = self.layout_sections(content_area);
        Paragraph::new(self.progress(usize::from(content_area.width)))
            .render(sections.progress_area, buf);
        HyperlinkParagraph::new(&sections.question_lines, question_accent(surface))
            .render(sections.question_area, buf);

        if self.other_selected() {
            self.render_inline_options(sections.options_area, buf, &sections.option_lines);
        } else if self.has_options() {
            self.render_scrollable_options(sections.options_area, buf, &sections.option_lines);
        }

        if !self.has_options() {
            self.composer.render_inline_input(sections.notes_area, buf);
        }

        let footer_area = Rect::new(
            content_area.x,
            sections.notes_area.bottom() + sections.spacer_after_input,
            content_area.width,
            sections.footer_lines,
        );
        let input_bottom = if self.other_selected() {
            sections.options_area.bottom()
        } else {
            sections.notes_area.bottom()
        };
        if self.focus_is_notes()
            && footer_area.y > input_bottom
            && let Some(mode) = self.composer.vim_mode_indicator_span()
        {
            Line::from(mode).right_aligned().render(
                Rect::new(
                    content_area.x,
                    footer_area.y - 1,
                    content_area.width,
                    /*height*/ 1,
                ),
                buf,
            );
        }
        let option_tip = sections.show_option_tip.then(|| self.option_tip());
        let lines = self
            .footer_lines(footer_area.width, option_tip)
            .into_iter()
            .map(|line| truncate_line_word_boundary_with_ellipsis(line, footer_area.width as usize))
            .map(|line| panel_hint(line, surface))
            .collect::<Vec<_>>();
        Paragraph::new(lines).render(footer_area, buf);
        // A short terminal may fit the question and answer but no footer.
        self.needs_redraw.set(false);
    }

    fn cursor_pos(&self, area: Rect) -> Option<(u16, u16)> {
        if !self.focus_is_notes() {
            return None;
        }
        let content_area = menu_surface_inset(area);
        if content_area.width == 0 || content_area.height == 0 {
            return None;
        }
        let sections = self.layout_sections(content_area);
        let input_area = if self.other_selected() {
            self.other_input_area(sections.options_area)
        } else {
            sections.notes_area
        };
        if input_area.width == 0 || input_area.height == 0 {
            return None;
        }
        self.composer.inline_cursor_pos(input_area)
    }
}

impl AsyncQuestions {
    pub(super) fn footer_lines(
        &self,
        width: u16,
        option_tip: Option<Span<'static>>,
    ) -> Vec<Line<'static>> {
        if !self.focus_is_notes()
            && let Some(flash) = self.composer.inline_flash()
        {
            return vec![flash];
        }
        let mut tips = Vec::new();
        let (submit, skip) = match self.skip_action() {
            Some(PageAction::Next) => ("next", "skip"),
            Some(PageAction::Send) => ("send", "skip and send"),
            Some(PageAction::Queue) => ("queue", "skip and queue"),
            None if self.queue_on_submit.get() => ("queue", "skip"),
            None => ("send", "skip"),
        };
        let chat_hint = |action| self.keymap.primary_hint(KeymapContext::Chat, action);
        let (context, action) = if self.focus_is_notes() {
            (KeymapContext::Composer, "submit")
        } else {
            (KeymapContext::List, "accept")
        };
        // Existing cross-context keymaps keep chat priority in questions.
        if let Some(key) = self.keymap.primary_hint(context, action)
            && (self.focus_is_notes()
                || !matches!(key, crate::key_hint::ShortcutHint::Single(binding)
                    if self.keymap.chat.interrupt_turn.contains(&binding)
                        || self.keymap.chat.edit_queued_message.contains(&binding)))
        {
            tips.push(crate::footer_hint::shortcut(&key.display_label(), submit));
        }
        if let Some(key) = chat_hint("skip_question") {
            tips.push(crate::footer_hint::shortcut(&key.display_label(), skip));
        }
        tips.extend(option_tip.map(Line::from));
        if let Some(key) = chat_hint("prompt_stack_back") {
            let label = if self.state.current_idx > 0 {
                "prev question"
            } else {
                "main prompt"
            };
            tips.push(crate::footer_hint::shortcut(&key.display_label(), label));
        }
        let next = if self.state.current_idx + 1 < self.state.pending.len() {
            Some("next question")
        } else if self.has_queued_messages {
            Some("queued messages")
        } else {
            None
        };
        if let Some(label) = next
            && let Some(key) = chat_hint("edit_queued_message")
        {
            tips.push(crate::footer_hint::shortcut(&key.display_label(), label));
        }
        let mut lines = Vec::new();
        let mut line = Line::default();
        for tip in tips {
            if !line.spans.is_empty() {
                if line.width() + TIP_SEPARATOR.len() + tip.width() > usize::from(width) {
                    lines.push(std::mem::take(&mut line));
                } else {
                    line.spans.push(TIP_SEPARATOR.into());
                }
            }
            line.spans.extend(tip.spans);
        }
        lines.push(line);
        lines
    }

    pub(super) fn option_tip(&self) -> Span<'static> {
        format!(
            "option {}/{}",
            self.selected_option_index().unwrap_or(0) + 1,
            self.options_len()
        )
        .dim()
    }
}
