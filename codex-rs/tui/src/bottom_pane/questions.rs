//! Own question-editor creation, restoration, and the collapsed entry point.

use super::pending_input_preview::PendingInputPreviewContent;
use super::selection_popup_common::menu_surface_inset;
use super::*;
use crate::line_truncation::truncate_line_with_ellipsis_if_overflow;
use crate::markdown_render::question_preview;
use ratatui::style::Style;

impl BottomPane {
    pub(crate) fn push_async_questions(
        &mut self,
        message_id: &str,
        questions: &[codex_protocol::items::AsyncUserInputQuestion],
    ) {
        self.question_editor().append(message_id, questions);
        self.request_redraw();
    }

    pub(crate) fn clear_pending_questions(&mut self) {
        if let Some(questions) = &mut self.questions {
            questions.clear_pending();
            self.request_redraw();
        }
    }

    pub(crate) fn question_editor(&mut self) -> &mut AsyncQuestions {
        self.questions.get_or_insert_with(|| {
            let mut questions = AsyncQuestions::new(
                self.app_event_tx.clone(),
                self.has_input_focus,
                self.enhanced_keys_supported,
                self.disable_paste_burst,
                self.keymap.clone(),
            );
            questions.set_vim_enabled(self.composer.is_vim_enabled());
            Box::new(questions)
        })
    }

    pub(crate) fn restore_questions(&mut self, state: Option<QuestionState>) {
        if let Some(state) = state {
            self.question_editor().restore(state);
        }
        self.request_redraw();
    }

    /// Append recovered answers after turn finalization, retaining existing composer elements.
    pub(crate) fn append_question_drafts(&mut self, drafts: &[String]) {
        if drafts.is_empty() {
            return;
        }
        self.composer
            .edit_stored_draft(|composer| composer.append_recovered_drafts(&drafts.join("\n\n")));
        self.request_redraw();
    }

    pub(crate) fn question_input_enabled(&self) -> bool {
        self.composer.input_enabled() && !self.composer.blocks_direct_input()
    }

    pub(crate) fn has_pending_questions(&self) -> bool {
        self.questions
            .as_ref()
            .is_some_and(|q| q.unanswered_count() > 0)
    }

    pub(super) fn question_summary<'a>(
        &'a self,
        options: ComposerRenderOptions<'a>,
    ) -> Option<QuestionSummary<'a>> {
        let questions = self.questions.as_deref()?;
        if questions.expanded
            || options.unfocused
            || options.hide_questions
            || !self.question_input_enabled()
        {
            return None;
        }
        Some(QuestionSummary {
            questions,
            current: questions.current_question()?,
            queue: PendingInputPreviewContent(&self.pending_input_preview),
            gap: options.composer_gap,
        })
    }
}

pub(super) struct QuestionSummary<'a> {
    questions: &'a AsyncQuestions,
    current: &'a codex_protocol::items::AsyncUserInputQuestion,
    queue: PendingInputPreviewContent<'a>,
    gap: Option<&'a ComposerGap>,
}

/// Follow the terminal palette, including the configured accent and ANSI fallback.
pub(super) fn question_surface() -> Style {
    let accent = crate::style::accent_style().fg.unwrap_or_default();
    let Some((accent, background)) =
        crate::style::explicit_rgb(accent).zip(crate::terminal_palette::default_bg())
    else {
        return crate::style::user_message_style();
    };
    let fill = crate::terminal_palette::best_color(crate::color::blend(
        accent, background, /*alpha*/ 0.15,
    ));
    Style::default()
        .bg(fill)
        .fg(crate::style::readable_color_on(
            ratatui::style::Color::Reset,
            Some(fill),
        ))
}

pub(super) fn question_accent(surface: Style) -> Style {
    let accent = crate::style::accent_style().not_bold();
    accent.fg(crate::style::readable_color_on(
        accent.fg.unwrap_or_default(),
        surface.bg,
    ))
}

pub(super) fn panel_hint(mut line: Line<'static>, surface: Style) -> Line<'static> {
    for span in &mut line.spans {
        span.style.fg = span
            .style
            .fg
            .map(|fg| crate::style::readable_color_on(fg, surface.bg));
    }
    line
}

impl QuestionSummary<'_> {
    fn footer(&self, width: usize) -> Option<Line<'static>> {
        let key = self.queue.0.edit_binding?;
        let mut hint = crate::footer_hint::shortcut(&key.display_label(), "to answer");
        if hint.width() > width {
            hint = Line::from(key.spans());
        }
        (hint.width() <= width).then_some(hint)
    }

    pub(super) fn lines(&self, width: usize, height: usize) -> Vec<Line<'static>> {
        if height == 0 {
            return Vec::new();
        }
        let surface = question_surface();
        let mut lines = Vec::new();
        let footer = self.footer(width).filter(|_| height > 1);
        let body = height - usize::from(footer.is_some());
        if body > 1 {
            lines.push(self.questions.progress(width));
        }
        let title = question_preview(&self.current.title).style(question_accent(surface));
        lines.push(truncate_line_with_ellipsis_if_overflow(title, width));
        let choices = self.current.options.as_deref().unwrap_or_default();
        let rows = choices.len().min(3);
        let available = body - lines.len();
        if rows > 0 && rows <= available {
            if available > rows + 1 {
                lines.push(Line::default());
            }
            let visible = if choices.len() > 3 { 2 } else { rows };
            for (index, label) in choices[..visible].iter().enumerate() {
                let number = index + 1;
                let mut option = Line::from(format!("  {number}. "));
                option.spans.extend(question_preview(label).spans);
                lines.push(truncate_line_with_ellipsis_if_overflow(option, width));
            }
            if choices.len() > visible {
                let remaining = choices.len() - visible;
                lines.push(Line::from(format!("     … {remaining} more options").dim()));
            }
        }
        if let Some(mut hint) = footer {
            if body == 1 && self.questions.unanswered_count() > 1 {
                let count = format!(" · {}", self.questions.progress_prefix_text()).dim();
                if hint.width() + count.width() <= width {
                    hint.push_span(count);
                }
            }
            if lines.len() < body {
                lines.push(Line::default());
            }
            lines.push(panel_hint(hint, surface));
        }
        lines
    }
}

impl Renderable for QuestionSummary<'_> {
    fn render(&self, mut area: Rect, buf: &mut Buffer) {
        // Activity and approvals already own their rows. Keep queued input ahead
        // of optional suggestions, but don't let a long queue bury the shortcut.
        let queued = self.queue.desired_height(area.width);
        let height = queued
            .min(area.height.saturating_sub(2).max(1))
            .min(area.height);
        self.queue.render(Rect { height, ..area }, buf);
        area.y += height;
        area.height -= height;
        if area.is_empty() {
            return;
        }
        let mut inner = menu_surface_inset(area);
        let lines = self.lines(usize::from(inner.width), usize::from(area.height));
        inner.height = lines.len() as u16;
        inner.y = area.bottom() - inner.height;
        if (self.gap.is_some() || queued > 0) && inner.y > area.y + 1 {
            if let Some(gap) = self.gap {
                gap.render(Rect { height: 1, ..area }, buf);
            }
            area.y += 1;
            area.height -= 1;
        }
        buf.set_style(area, question_surface());
        Paragraph::new(lines).render(inner, buf);
    }

    fn desired_height(&self, width: u16) -> u16 {
        let queued = self.queue.desired_height(width);
        let inner = menu_surface_inset(Rect::new(0, 0, width, u16::MAX));
        let choices = self.current.options.as_ref().map_or(0, Vec::len).min(3) as u16;
        queued.saturating_add(
            u16::from(self.gap.is_some() || queued > 0)
                + inner.y
                + 2
                + choices
                + u16::from(choices > 0)
                + 2 * u16::from(self.footer(usize::from(inner.width)).is_some()),
        )
    }
}
