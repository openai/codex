use crate::terminal_hyperlinks::HyperlinkLine;
use crate::terminal_hyperlinks::HyperlinkRows;
use crossterm::event::KeyCode;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Stylize;
use ratatui::text::Line;

use crate::key_hint;
use crate::render::renderable::FlexRenderable;
use crate::render::renderable::Renderable;
use crate::status_indicator_widget::StatusIndicator;
use crate::wrapping::RtOptions;
use crate::wrapping::adaptive_wrap_lines;

/// Widget that displays pending steers plus follow-up inputs held while a turn is in progress.
///
/// The widget renders pending steers first, then rejected steers that will be
/// resubmitted at end of turn, then ordinary queued user messages. Pending
/// steers explain that they will be submitted after the next tool/result
/// boundary unless the user invokes the interrupt binding to send them
/// immediately. The edit hint at the bottom only appears when there are actual
/// queued user inputs to pop back into the composer. The displayed binding is
/// configurable via [`set_edit_binding`](Self::set_edit_binding).
pub(crate) struct PendingInputPreview {
    pub(super) painted_steer_hint: std::cell::Cell<bool>,
    pub pending_steers: Vec<String>,
    pub rejected_steers: Vec<String>,
    pub queued_messages: Vec<String>,
    /// Key combination rendered in the hint line. Defaults to Shift+Left.
    pub(super) edit_binding: Option<key_hint::ShortcutHint>,
    /// Key combination rendered for immediately interrupting and sending steers.
    interrupt_binding: Option<key_hint::ShortcutHint>,
}

enum QuestionPresence {
    Absent,
    Present,
}

const PREVIEW_LINE_LIMIT: usize = 3;

impl PendingInputPreview {
    pub(crate) fn new() -> Self {
        Self {
            painted_steer_hint: Default::default(),
            pending_steers: Vec::new(),
            rejected_steers: Vec::new(),
            queued_messages: Vec::new(),
            edit_binding: Some(key_hint::shift(KeyCode::Left).into()),
            interrupt_binding: Some(key_hint::plain(KeyCode::Esc).into()),
        }
    }

    /// Replace the keybinding shown in the hint line at the bottom of the
    /// queued-messages list.  The caller is responsible for also wiring the
    /// corresponding key event handler.
    pub(crate) fn set_edit_binding(&mut self, binding: Option<key_hint::ShortcutHint>) {
        self.edit_binding = binding;
    }

    pub(crate) fn set_interrupt_binding(&mut self, binding: Option<key_hint::ShortcutHint>) {
        self.interrupt_binding = binding;
    }

    fn push_truncated_preview_lines(
        lines: &mut Vec<HyperlinkLine>,
        wrapped: Vec<HyperlinkLine>,
        overflow_line: Line<'static>,
    ) {
        let wrapped_len = wrapped.len();
        lines.extend(wrapped.into_iter().take(PREVIEW_LINE_LIMIT));
        if wrapped_len > PREVIEW_LINE_LIMIT {
            lines.push(HyperlinkLine::new(overflow_line));
        }
    }

    fn push_section_header(lines: &mut Vec<HyperlinkLine>, width: u16, header: Line<'static>) {
        let mut spans = vec!["• ".dim()];
        spans.extend(header.spans);
        lines.extend(crate::terminal_hyperlinks::plain_hyperlink_lines(
            adaptive_wrap_lines(
                std::iter::once(Line::from(spans)),
                RtOptions::new(width as usize).subsequent_indent(Line::from("  ".dim())),
            ),
        ));
    }

    fn layout(&self, width: u16, questions: QuestionPresence) -> (HyperlinkRows, Option<usize>) {
        let has_questions = matches!(questions, QuestionPresence::Present);
        if (self.pending_steers.is_empty()
            && self.rejected_steers.is_empty()
            && self.queued_messages.is_empty())
            || width < 4
        {
            return (HyperlinkRows::from(Vec::new()), None);
        }

        let mut lines = vec![];
        let mut hint_height = None;

        if !self.pending_steers.is_empty() {
            let mut header = vec!["Messages to be submitted after next tool call".into()];
            if let Some(interrupt_binding) = self.interrupt_binding {
                header.push(" (press ".dim());
                header.extend(interrupt_binding.spans());
                header.push(" to interrupt and send immediately)".dim());
            }
            Self::push_section_header(&mut lines, width, Line::from(header));

            hint_height = self.interrupt_binding.map(|_| lines.len());

            for steer in &self.pending_steers {
                let wrapped = wrap_preview_lines(
                    steer
                        .lines()
                        .take(PREVIEW_LINE_LIMIT + 1)
                        .map(|line| Line::from(line.to_owned().dim())),
                    RtOptions::new(width as usize)
                        .initial_indent(Line::from("  ↳ ".dim()))
                        .subsequent_indent(Line::from("    ")),
                );
                Self::push_truncated_preview_lines(&mut lines, wrapped, Line::from("    …".dim()));
            }
        }

        if !self.rejected_steers.is_empty() {
            if !lines.is_empty() {
                lines.push(HyperlinkLine::new(Line::from("")));
            }
            Self::push_section_header(
                &mut lines,
                width,
                "Messages to be submitted at end of turn".into(),
            );

            for steer in &self.rejected_steers {
                let wrapped = wrap_preview_lines(
                    steer
                        .lines()
                        .take(PREVIEW_LINE_LIMIT + 1)
                        .map(|line| Line::from(line.to_owned().dim())),
                    RtOptions::new(width as usize)
                        .initial_indent(Line::from("  ↳ ".dim()))
                        .subsequent_indent(Line::from("    ")),
                );
                Self::push_truncated_preview_lines(&mut lines, wrapped, Line::from("    …".dim()));
            }
        }

        if !self.queued_messages.is_empty() {
            if !lines.is_empty() {
                lines.push(HyperlinkLine::new(Line::from("")));
            }
            Self::push_section_header(&mut lines, width, "Queued follow-up inputs".into());

            for message in &self.queued_messages {
                let wrapped = wrap_preview_lines(
                    message
                        .lines()
                        .take(PREVIEW_LINE_LIMIT + 1)
                        .map(|line| Line::from(line.to_owned().dim().italic())),
                    RtOptions::new(width as usize)
                        .initial_indent(Line::from("  ↳ ".dim()))
                        .subsequent_indent(Line::from("    ")),
                );
                Self::push_truncated_preview_lines(
                    &mut lines,
                    wrapped,
                    Line::from("    …".dim().italic()),
                );
            }
        }

        if !self.queued_messages.is_empty()
            && !has_questions
            && let Some(edit_binding) = self.edit_binding
        {
            let mut hint = Line::from("    ");
            hint.spans.extend(edit_binding.spans());
            hint.spans.push(" edit last queued message".dim());
            lines.push(HyperlinkLine::new(hint));
        }

        (HyperlinkRows::from(lines), hint_height)
    }

    fn render_preview(&self, area: Rect, buf: &mut Buffer, questions: QuestionPresence) {
        let (rows, hint_height) = self.layout(area.width, questions);
        rows.render(area, buf);
        self.painted_steer_hint
            .set(hint_height.is_some_and(|height| height <= usize::from(area.height)));
    }
}

/// Preserve complete destinations while clipping oversized tokens to the preview width.
fn wrap_preview_lines(
    lines: impl IntoIterator<Item = Line<'static>>,
    options: RtOptions<'static>,
) -> Vec<HyperlinkLine> {
    lines
        .into_iter()
        .enumerate()
        .flat_map(|(index, line)| {
            let source = crate::terminal_hyperlinks::annotate_web_urls_in_line(line);
            let options = if index == 0 {
                options.clone()
            } else {
                options
                    .clone()
                    .initial_indent(options.subsequent_indent.clone())
            };
            let width = options.width;
            let wrapped = crate::wrapping::adaptive_wrap_line_with_source(&source.line, options);
            let mut lines = crate::terminal_hyperlinks::remap_source_wrapped_line(&source, wrapped);
            for line in &mut lines {
                line.line =
                    crate::line_truncation::truncate_line_to_width(line.line.clone(), width);
                let visible_width = crate::line_truncation::line_width(&line.line);
                line.hyperlinks.retain_mut(|link| {
                    link.columns.end = link.columns.end.min(visible_width);
                    !link.columns.is_empty()
                });
            }
            lines
        })
        .collect()
}

impl Renderable for PendingInputPreview {
    fn render(&self, area: Rect, buf: &mut Buffer) {
        if area.is_empty() {
            return;
        }

        self.render_preview(area, buf, QuestionPresence::Absent);
    }

    fn desired_height(&self, width: u16) -> u16 {
        self.layout(width, QuestionPresence::Absent)
            .0
            .desired_height(width)
    }
}

/// Reserve the status row first, but paint it after the previews. Only a complete
/// steer header in this frame can take over the interrupt shortcut.
pub(super) struct StatusWithSteers<'a> {
    pub(super) status: StatusIndicator<'a>,
    pub(super) previews: FlexRenderable<'a>,
    pub(super) input: &'a PendingInputPreview,
}

impl Renderable for StatusWithSteers<'_> {
    fn desired_height(&self, width: u16) -> u16 {
        self.status
            .without_interrupt_hint()
            .desired_height(width)
            .saturating_add(self.previews.desired_height(width))
    }

    fn render(&self, mut area: Rect, buf: &mut Buffer) {
        let compact = self.status.without_interrupt_hint();
        let height = compact.desired_height(area.width).min(area.height);
        let status_area = Rect { height, ..area };
        area.y += height;
        area.height -= height;
        self.input.painted_steer_hint.set(false);
        self.previews.render(area, buf);
        let status = if self.input.painted_steer_hint.get() {
            compact
        } else {
            self.status
        };
        status.render(status_area, buf);
    }
}

/// Pending questions take over the shortcut for editing queued messages.
pub(super) struct PendingInputPreviewContent<'a>(pub(super) &'a PendingInputPreview);

impl Renderable for PendingInputPreviewContent<'_> {
    fn render(&self, area: Rect, buf: &mut Buffer) {
        self.0.render_preview(area, buf, QuestionPresence::Present);
    }

    fn desired_height(&self, width: u16) -> u16 {
        self.0
            .layout(width, QuestionPresence::Present)
            .0
            .desired_height(width)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use insta::assert_snapshot;
    use pretty_assertions::assert_eq;

    #[test]
    fn desired_height_empty() {
        let queue = PendingInputPreview::new();
        assert_eq!(queue.desired_height(/*width*/ 40), 0);
    }

    #[test]
    fn oversized_preview_urls_keep_complete_destinations() {
        let url = "https://github.com/openai/codex/pull/12345?diff=split";
        for section in 0..3 {
            let mut queue = PendingInputPreview::new();
            let messages = match section {
                0 => &mut queue.pending_steers,
                1 => &mut queue.rejected_steers,
                2 => &mut queue.queued_messages,
                _ => unreachable!(),
            };
            messages.push(format!("Review {url}"));
            let area = Rect::new(0, 0, 32, queue.desired_height(/*width*/ 32));
            let mut buf = Buffer::empty(area);
            queue.render(area, &mut buf);
            let linked = buf
                .content
                .iter()
                .filter(|cell| cell.symbol().contains("\x1b]8;;"))
                .map(|cell| {
                    assert!(cell.symbol().starts_with(&format!("\x1b]8;;{url}\x07")));
                    crate::terminal_hyperlinks::strip_osc8(cell.symbol())
                })
                .collect::<String>();
            assert!(!linked.is_empty() && url.starts_with(&linked));
            if section == 2 {
                let visible = buf
                    .content
                    .chunks(32)
                    .map(|row| {
                        row.iter()
                            .map(|cell| crate::terminal_hyperlinks::strip_osc8(cell.symbol()))
                            .collect::<String>()
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                assert_snapshot!("render_oversized_preview_url", visible);
            }
        }
    }

    #[test]
    fn narrow_preview_clips_the_overflow_and_edit_hint() {
        let mut queue = PendingInputPreview::new();
        queue
            .queued_messages
            .push("First\nSecond\nThird\nFourth".to_string());
        let width = 4;
        let area = Rect::new(0, 0, width, queue.desired_height(width));
        let mut buf = Buffer::empty(area);
        queue.render(area, &mut buf);
        assert_snapshot!("render_narrow_preview", format!("{buf:?}"));
    }

    #[test]
    fn render_one_message() {
        let mut queue = PendingInputPreview::new();
        queue.queued_messages.push("Hello, world!".to_string());
        let width = 40;
        let height = queue.desired_height(width);
        let mut buf = Buffer::empty(Rect::new(0, 0, width, height));
        queue.render(Rect::new(0, 0, width, height), &mut buf);
        assert_snapshot!("render_one_message", format!("{buf:?}"));
    }

    #[test]
    fn render_two_messages() {
        let mut queue = PendingInputPreview::new();
        queue.queued_messages.push("Hello, world!".to_string());
        queue
            .queued_messages
            .push("This is another message".to_string());
        let width = 40;
        let height = queue.desired_height(width);
        let mut buf = Buffer::empty(Rect::new(0, 0, width, height));
        queue.render(Rect::new(0, 0, width, height), &mut buf);
        assert_snapshot!("render_two_messages", format!("{buf:?}"));
    }

    #[test]
    fn render_more_than_three_messages() {
        let mut queue = PendingInputPreview::new();
        queue.queued_messages.push("Hello, world!".to_string());
        queue
            .queued_messages
            .push("This is another message".to_string());
        queue
            .queued_messages
            .push("This is a third message".to_string());
        queue
            .queued_messages
            .push("This is a fourth message".to_string());
        let width = 40;
        let height = queue.desired_height(width);
        let mut buf = Buffer::empty(Rect::new(0, 0, width, height));
        queue.render(Rect::new(0, 0, width, height), &mut buf);
        assert_snapshot!("render_more_than_three_messages", format!("{buf:?}"));
    }

    #[test]
    fn render_wrapped_message() {
        let mut queue = PendingInputPreview::new();
        queue
            .queued_messages
            .push("This is a longer message that should be wrapped".to_string());
        queue
            .queued_messages
            .push("This is another message".to_string());
        let width = 40;
        let height = queue.desired_height(width);
        let mut buf = Buffer::empty(Rect::new(0, 0, width, height));
        queue.render(Rect::new(0, 0, width, height), &mut buf);
        assert_snapshot!("render_wrapped_message", format!("{buf:?}"));
    }

    #[test]
    fn render_many_line_message() {
        let mut queue = PendingInputPreview::new();
        queue
            .queued_messages
            .push("This is\na message\nwith many\n\nlines".to_string());
        let width = 40;
        let height = queue.desired_height(width);
        let mut buf = Buffer::empty(Rect::new(0, 0, width, height));
        queue.render(Rect::new(0, 0, width, height), &mut buf);
        assert_snapshot!("render_many_line_message", format!("{buf:?}"));
    }

    #[test]
    fn long_url_like_message_does_not_expand_into_wrapped_ellipsis_rows() {
        let mut queue = PendingInputPreview::new();
        queue.queued_messages.push(
            "example.test/api/v1/projects/alpha-team/releases/2026-02-17/builds/1234567890/artifacts/reports/performance/summary/detail/session_id=abc123def456ghi789"
                .to_string(),
        );

        let width = 36;
        let height = queue.desired_height(width);
        assert_eq!(
            height, 3,
            "expected header, one message row, and hint row for URL-like token"
        );

        let mut buf = Buffer::empty(Rect::new(0, 0, width, height));
        queue.render(Rect::new(0, 0, width, height), &mut buf);

        let rendered_rows = (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| buf[(x, y)].symbol().chars().next().unwrap_or(' '))
                    .collect::<String>()
            })
            .collect::<Vec<_>>();

        assert!(
            !rendered_rows.iter().any(|row| row.contains('…')),
            "expected no wrapped-ellipsis row for URL-like token, got rows: {rendered_rows:?}"
        );
    }

    #[test]
    fn render_one_pending_steer() {
        let mut queue = PendingInputPreview::new();
        queue.pending_steers.push("Please continue.".to_string());
        let width = 48;
        let height = queue.desired_height(width);
        let mut buf = Buffer::empty(Rect::new(0, 0, width, height));
        queue.render(Rect::new(0, 0, width, height), &mut buf);
        assert_snapshot!("render_one_pending_steer", format!("{buf:?}"));
    }

    #[test]
    fn render_one_pending_steer_with_remapped_interrupt_binding() {
        let mut queue = PendingInputPreview::new();
        queue.pending_steers.push("Please continue.".to_string());
        queue.set_interrupt_binding(Some(key_hint::plain(KeyCode::F(12)).into()));
        let width = 48;
        let height = queue.desired_height(width);
        let mut buf = Buffer::empty(Rect::new(0, 0, width, height));
        queue.render(Rect::new(0, 0, width, height), &mut buf);
        assert_snapshot!(
            "render_one_pending_steer_with_remapped_interrupt_binding",
            format!("{buf:?}")
        );
    }

    #[test]
    fn render_pending_steers_above_queued_messages() {
        let mut queue = PendingInputPreview::new();
        queue.pending_steers.push("Please continue.".to_string());
        queue
            .pending_steers
            .push("Check the last command output.".to_string());
        queue
            .rejected_steers
            .push("Rejected steer that will be retried.".to_string());
        queue
            .queued_messages
            .push("Queued follow-up question".to_string());
        let width = 52;
        let height = queue.desired_height(width);
        let mut buf = Buffer::empty(Rect::new(0, 0, width, height));
        queue.render(Rect::new(0, 0, width, height), &mut buf);
        assert_snapshot!(
            "render_pending_steers_above_queued_messages",
            format!("{buf:?}")
        );
    }

    #[test]
    fn render_multiline_pending_steer_uses_single_prefix_and_truncates() {
        let mut queue = PendingInputPreview::new();
        queue
            .pending_steers
            .push("First line\nSecond line\nThird line\n\nFourth line".to_string());
        let width = 48;
        let height = queue.desired_height(width);
        let mut buf = Buffer::empty(Rect::new(0, 0, width, height));
        queue.render(Rect::new(0, 0, width, height), &mut buf);
        assert_snapshot!(
            "render_multiline_pending_steer_uses_single_prefix_and_truncates",
            format!("{buf:?}")
        );
    }
}
