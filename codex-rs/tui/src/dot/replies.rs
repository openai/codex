//! Project reply metadata into a short quoted parent and a link to its exchange.
use super::irc::DotMessageCell;
use super::irc::QuoteStyle;
use super::irc::ReplyLabel;
use super::transport::Content;
use super::transport::Message;
use super::transport::ReplyPreview;
use super::transport::ReplyTo;
use crate::terminal_hyperlinks::HyperlinkLine;
use crate::terminal_hyperlinks::TerminalHyperlink;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Stylize;
use ratatui::text::Line;
use ratatui::widgets::Widget;

impl Message {
    pub(crate) fn reply_preview(&self, viewer: &str, member: &str) -> Option<ReplyPreview> {
        if self.deleted_at.is_some() {
            return Some(ReplyPreview {
                account_user_id: None,
                content: None,
                updated_at: self.updated_at,
                deleted_at: self.deleted_at,
            });
        }
        self.is_participant_message(viewer, member)
            .then(|| ReplyPreview {
                account_user_id: self.account_user_id.clone(),
                content: Some(self.content.clone()),
                updated_at: self.updated_at,
                deleted_at: None,
            })
    }

    pub(crate) fn is_confirmed_participant_message(&self, viewer: &str, member: &str) -> bool {
        !self.id.starts_with("local:") && self.is_participant_message(viewer, member)
    }

    /// Both transcript projections contain only messages from the viewer and their Dot.
    pub(crate) fn reply_blocked(&self, viewer: &str) -> Option<&'static str> {
        if self.account_user_id.as_deref() == Some(viewer) {
            Some("You can only reply to messages from your Dot.")
        } else if self.role != "user"
            || self.account_user_id.is_none()
            || self.deleted_at.is_some()
            || self.id.starts_with("local:")
        {
            Some("This message is unavailable for replies.")
        } else {
            None
        }
    }
}

impl ReplyTo {
    pub(crate) fn preview_text(&self) -> String {
        let Some(parent) = &self.message else {
            return "Original message unavailable".into();
        };
        if parent.deleted_at.is_some() {
            return "Original message deleted".into();
        }
        parent.content.as_ref().map_or_else(
            || "Original message unavailable".into(),
            Content::preview_text,
        )
    }
}

impl Content {
    pub(crate) fn preview_text(&self) -> String {
        if !self.has_body() {
            return self
                .attachments
                .iter()
                .find_map(|a| match a {
                    super::transport::Attachment::Automation {
                        label: Some(label), ..
                    } => Some(label.title.clone()),
                    _ => None,
                })
                .unwrap_or_else(|| "Original message unavailable".into());
        }
        let safe = self.sanitized_text();
        let mut plain = String::new();
        for event in pulldown_cmark::Parser::new(&safe) {
            use pulldown_cmark::Event;
            match event {
                Event::Text(text) | Event::Code(text) => plain.push_str(&text),
                Event::HardBreak
                | Event::SoftBreak
                | Event::End(pulldown_cmark::TagEnd::Paragraph) => plain.push(' '),
                _ => {}
            }
        }
        let label = plain.split_whitespace().collect::<Vec<_>>().join(" ");
        if label.is_empty() {
            "Attachment".into()
        } else {
            label
        }
    }
}

pub(crate) struct ComposerQuote<'a> {
    pub(crate) target: &'a ReplyTo,
    pub(crate) show_cancel: bool,
}

impl crate::render::renderable::Renderable for ComposerQuote<'_> {
    fn desired_height(&self, _width: u16) -> u16 {
        2
    }

    fn render(&self, area: Rect, buf: &mut Buffer) {
        let author = crate::history_cell::sanitize_user_text(
            self.target
                .composer_author
                .as_deref()
                .unwrap_or("message")
                .into(),
        );
        let width = usize::from(area.width);
        let hint = if self.show_cancel && width >= 28 {
            "  Esc cancel"
        } else {
            ""
        };
        let mut heading = crate::line_truncation::truncate_line_with_ellipsis_if_overflow(
            Line::from(format!("↪ Replying to {author}").bold()),
            width.saturating_sub(hint.len()),
        );
        heading.push_span(hint.dim());
        let preview = crate::line_truncation::truncate_line_with_ellipsis_if_overflow(
            Line::from(self.target.preview_text().fg(crate::style::accent_color())),
            width,
        );
        ratatui::widgets::Paragraph::new(vec![heading, preview]).render(area, buf);
    }
}

pub(super) fn quote(cell: &DotMessageCell, width: usize) -> Option<HyperlinkLine> {
    let link = match cell.quote? {
        QuoteStyle::Gutter => return None,
        QuoteStyle::Plain => false,
        QuoteStyle::Link => true,
    };
    let reply = cell.message.reply_to.as_ref()?;
    let label = match reply
        .message
        .as_ref()
        .and_then(|parent| parent.account_user_id.as_deref())
    {
        Some(author) if author == cell.viewer => "↪ In reply to you · ",
        Some(_) => "↪ In reply to dot · ",
        None => "↪ In reply to · ",
    };
    let quote = crate::line_truncation::truncate_line_with_ellipsis_if_overflow(
        Line::from(vec![
            label.fg(crate::style::accent_color()),
            reply.preview_text().dim(),
        ]),
        width,
    );
    Some(if link {
        exchange_link(cell, quote)
    } else {
        HyperlinkLine::new(quote)
    })
}

pub(super) fn replies(cell: &DotMessageCell) -> Option<HyperlinkLine> {
    let label = match cell.reply_label.as_ref()? {
        ReplyLabel::Inline => return None,
        ReplyLabel::Unknown => "View replies ›".to_owned(),
        ReplyLabel::Count(1) => "1 reply ›".to_owned(),
        ReplyLabel::Count(count) => format!("{count} replies ›"),
    };
    Some(exchange_link(cell, Line::from(label.dim())))
}

fn exchange_link(cell: &DotMessageCell, line: Line<'static>) -> HyperlinkLine {
    let mut row = HyperlinkLine::new(line);
    row.hyperlinks.push(TerminalHyperlink::dot_exchange(
        0..row.width(),
        &cell.message.id,
    ));
    row
}
