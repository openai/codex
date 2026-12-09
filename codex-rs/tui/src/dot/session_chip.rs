//! Render the title and status of a task attached to a Dot message.
use crate::line_truncation::truncate_line_with_ellipsis_if_overflow;
use crate::terminal_hyperlinks::HyperlinkLine;
use ratatui::style::Stylize;
use ratatui::text::Line;
use unicode_width::UnicodeWidthStr;

pub(super) fn render(icon: &'static str, title: &str, status: &str, width: usize) -> HyperlinkLine {
    let icon = if width < 8 { "" } else { icon };
    let budget = width.saturating_sub(icon.width());
    let state_width = status.width().min(budget.saturating_sub(14));
    let title_width = budget.saturating_sub(state_width + usize::from(state_width > 0) * 2);
    let label = truncate_line_with_ellipsis_if_overflow(Line::from(title.to_owned()), title_width);
    let mut line = Line::from(icon.dim());
    line.spans.extend(label.spans);
    if state_width > 0 {
        line.push_span("  ");
        line.spans.extend(
            truncate_line_with_ellipsis_if_overflow(
                Line::from(status.to_owned().dim()),
                state_width,
            )
            .spans,
        );
    }
    HyperlinkLine::new(line)
}
