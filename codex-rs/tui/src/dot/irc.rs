//! Render Dot messages with a responsive clock and speaker gutter.
use super::transport::Attachment;
use super::transport::FileInfo;
use super::transport::Message;
use super::transport::Preview;
use super::transport::automation::Label;
use super::transport::automation::Labels;
use crate::history_cell::HistoryCell;
use crate::terminal_hyperlinks::HyperlinkLine;
use crate::terminal_hyperlinks::prefix_hyperlink_lines;
use crate::terminal_hyperlinks::visible_lines;
use crate::transcript_view::TextLayout;
use chrono::Local;
use codex_protocol::ThreadId;
use ratatui::style::Stylize;
use ratatui::text::Line;
use ratatui::text::Span;
use std::sync::Arc;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

pub(super) fn clock_width(width: u16) -> usize {
    match width {
        68.. => 9,
        44.. => 5,
        _ => 0,
    }
}

struct Gutter {
    clock_width: usize,
    nick_width: usize,
    rail_width: usize,
}

impl Gutter {
    fn new(width: u16) -> Self {
        Self {
            clock_width: clock_width(width),
            nick_width: if width >= 16 { 4 } else { 0 },
            rail_width: match width {
                0 => 0,
                1..=2 => 1,
                3.. => 2,
            },
        }
    }

    fn text_left(&self) -> usize {
        self.clock_width + usize::from(self.clock_width > 0) + self.nick_width + self.rail_width
    }

    fn apply(
        &self,
        rows: Vec<HyperlinkLine>,
        mut nick: Span<'static>,
        clock: &str,
        reaction: &str,
    ) -> Vec<HyperlinkLine> {
        // Keep the separator even after the speaker and clock disappear at narrow widths.
        let rail = match self.rail_width {
            0 => "",
            1 => "│",
            2.. => "│ ",
        };
        let mut rows = prefix_hyperlink_lines(rows, rail.dim(), rail.dim());
        if self.nick_width > 0 {
            nick.content.to_mut().push(' ');
            rows = prefix_hyperlink_lines(rows, nick, " ".repeat(self.nick_width).into());
        }
        if self.clock_width > 0 {
            let width = self.clock_width;
            let padding = width.saturating_sub(clock.width() + reaction.width());
            rows = prefix_hyperlink_lines(
                rows,
                format!("{reaction}{}{clock} ", " ".repeat(padding)).dim(),
                " ".repeat(width + 1).into(),
            );
        }
        rows
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum QuoteStyle {
    Plain,
    Link,
    Gutter,
}

#[derive(PartialEq, Eq)]
pub(crate) enum ReplyLabel {
    Inline,
    Unknown,
    Count(usize),
}

#[derive(Clone)]
pub(crate) struct ReactionSpinner {
    pub started: std::time::Instant,
    pub motion: crate::motion::MotionMode,
    pub frames: crate::tui::FrameRequester,
}

impl ReactionSpinner {
    pub(super) fn glyph(&self) -> &'static str {
        crate::motion::loading_glyph(self.started, self.motion, &self.frames)
    }
}

impl PartialEq for ReactionSpinner {
    fn eq(&self, other: &Self) -> bool {
        self.started == other.started && self.motion == other.motion
    }
}

impl Eq for ReactionSpinner {}

#[derive(PartialEq, Eq)]
pub(crate) enum ReactionStatus {
    Pending(ReactionSpinner),
    Unconfirmed,
    Failed,
}

#[derive(PartialEq, Eq)]
pub(crate) struct DotMessageCell {
    pub quote: Option<QuoteStyle>,
    pub reaction_status: Option<ReactionStatus>,
    pub reply_label: Option<ReplyLabel>,
    pub message: Arc<Message>,
    pub viewer: String,
    pub show_time: bool,
    pub receipt: Option<String>,
    pub links: Vec<super::session::Link>,
}

impl std::fmt::Debug for DotMessageCell {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DotMessage").finish_non_exhaustive()
    }
}

impl DotMessageCell {
    pub(crate) fn from_cell(cell: &dyn HistoryCell) -> Option<&Self> {
        cell.as_any().downcast_ref()
    }

    pub(crate) fn has_files(&self) -> bool {
        self.message.content.has_files()
    }

    pub(crate) fn sanitized_text(&self) -> std::borrow::Cow<'_, str> {
        self.message.content.sanitized_text()
    }
}

impl HistoryCell for DotMessageCell {
    fn transcript_animation_tick(&self) -> Option<u64> {
        let ReactionStatus::Pending(spinner) = self.reaction_status.as_ref()? else {
            return None;
        };
        (spinner.motion == crate::motion::MotionMode::Animated)
            .then(|| spinner.started.elapsed().as_millis() as u64 / 100)
    }

    fn raw_lines(&self) -> Vec<Line<'static>> {
        self.sanitized_text()
            .lines()
            .map(|line| Line::from(line.to_owned()))
            .collect()
    }
    fn display_lines(&self, width: u16) -> Vec<Line<'static>> {
        visible_lines(self.display_hyperlink_lines(width))
    }
    fn transcript_hyperlink_lines(&self, width: u16) -> Vec<HyperlinkLine> {
        self.display_hyperlink_lines(width)
    }
    fn display_hyperlink_lines(&self, width: u16) -> Vec<HyperlinkLine> {
        self.layout(width, /*protocol*/ None, /*cell_size*/ None)
            .into_dot_lines()
    }
}

/// Only these parts produce a message row. Quotes, timestamps and receipts decorate it.
enum Part<'a> {
    Text(std::borrow::Cow<'a, str>),
    Session(ThreadId),
    Automation(&'a Label),
    File {
        file: &'a Option<FileInfo>,
        preview: &'a Option<Preview>,
        file_id: &'a Option<String>,
    },
}

fn markdown(text: &str, width: Option<usize>) -> Vec<HyperlinkLine> {
    crate::markdown_render::render_markdown_lines_with_width_cwd_and_hidden_link_destinations(
        text,
        width,
        /*cwd*/ None,
        &|_| false,
    )
}

impl Message {
    pub(crate) fn is_displayable(&self, viewer: &str, labels: &Labels) -> bool {
        self.parts(viewer, Some(labels)).next().is_some()
    }

    // Room queries use the current lookup. Projected cells carry their own labels.
    fn parts<'a>(
        &'a self,
        viewer: &str,
        labels: Option<&'a Labels>,
    ) -> impl Iterator<Item = Part<'a>> {
        let outgoing = self.account_user_id.as_deref() == Some(viewer);
        let text = self.content.sanitized_text();
        let trimmed = text.trim();
        // Ordinary prose always paints. For Markdown syntax, let the renderer decide
        // whether the source contains more than definitions or other invisible markup.
        let visible = !trimmed.is_empty()
            && (outgoing
                || trimmed.starts_with(char::is_alphanumeric)
                || markdown(&text, /*width*/ None)
                    .iter()
                    .any(|row| row.line.spans.iter().any(|s| s.content.trim().width() > 0)));
        visible
            .then_some(Part::Text(text))
            .into_iter()
            .chain(self.content.thread_ids().map(Part::Session))
            .chain(
                self.content
                    .attachments
                    .iter()
                    .filter_map(move |attachment| match attachment {
                        Attachment::File {
                            file,
                            preview,
                            file_id,
                        } => Some(Part::File {
                            file,
                            preview,
                            file_id,
                        }),
                        Attachment::Automation { id, label } if !outgoing => match labels {
                            Some(labels) => labels.get(id)?.as_ref(),
                            None => label.as_ref(),
                        }
                        .map(Part::Automation),
                        Attachment::Automation { .. }
                        | Attachment::Other
                        | Attachment::Thread { .. } => None,
                    }),
            )
    }
}

pub(crate) struct AttachmentRows {
    pub id: Option<String>,
    pub label: std::ops::Range<usize>,
    pub end: usize,
    pub downloadable: bool,
}

pub(crate) struct MessageFrame {
    pub message_id: String,
    pub files: Vec<AttachmentRows>,
    pub protocol: Option<crate::pets::ImageProtocol>,
    pub cell_size: Option<(u32, u32)>,
    pub text_left: usize,
    pub focus_column: usize,
    pub focus_rows: std::ops::Range<usize>,
}

impl DotMessageCell {
    pub(crate) fn layout(
        &self,
        width: u16,
        protocol: Option<crate::pets::ImageProtocol>,
        cell_size: Option<(u32, u32)>,
    ) -> TextLayout {
        let gutter = Gutter::new(width);
        let columns = usize::from(width)
            .saturating_sub(gutter.text_left())
            .saturating_sub(4)
            .max(1);
        let outgoing = self.message.account_user_id.as_ref() == Some(&self.viewer);
        let mut lines = Vec::new();
        let mut images = Vec::new();
        let mut before = Vec::new();
        let mut after = Vec::new();
        before.extend(super::replies::quote(self, columns));
        after.extend(super::replies::replies(self));
        let mut files = Vec::new();
        let parts = self.message.parts(&self.viewer, /*labels*/ None);
        parts.for_each(|part| match part {
            Part::Text(text) => {
                let body = text.replace('\t', "    ");
                lines = if outgoing {
                    body.split('\n')
                        .map(|line| HyperlinkLine::new(Line::from(line.to_string())))
                        .collect()
                } else {
                    markdown(&body, Some(columns))
                };
            }
            Part::Session(id) => {
                let (title, status) = self
                    .links
                    .iter()
                    .find(|link| link.id == id)
                    .map_or(("Managed session", "Loading"), |link| {
                        (link.title.as_str(), link.state)
                    });
                after.push(super::session_chip::render("›_ ", title, status, columns));
            }
            Part::Automation(label) => after.push(super::session_chip::render(
                "◷ ",
                &label.title,
                &label.status,
                columns,
            )),
            Part::File {
                file,
                preview,
                file_id,
            } => {
                let first = after.len();
                let name = file
                    .as_ref()
                    .and_then(|f| f.name.as_deref())
                    .or_else(|| preview.as_ref().and_then(|p| p.name.as_deref()))
                    .unwrap_or("Attachment");
                let name = crate::history_cell::sanitize_user_text(name.into());
                after.extend(
                    textwrap::wrap(&format!("📎 {name}"), columns)
                        .into_iter()
                        .map(|line| HyperlinkLine::new(Line::from(line.into_owned().dim()))),
                );
                let label = first..after.len();
                if let (Some(protocol), Some(preview)) = (protocol, preview)
                    && columns >= 3
                    && let Some(image) = crate::transcript_image::PreparedImage::fit_for_cells(
                        &preview.pixels,
                        (columns - 2) as u16,
                        protocol,
                        crate::transcript_image::PreviewKind::Inline,
                        cell_size,
                    )
                {
                    let start = after.len();
                    after.resize_with(
                        start + usize::from(image.image.rows),
                        HyperlinkLine::default,
                    );
                    images.push((start, gutter.text_left() as u16, image.image));
                }
                let downloadable = columns >= 3
                    && file
                        .as_ref()
                        .and_then(|f| f.mime_type.as_deref())
                        .and_then(super::transport::is_image_type)
                        != Some(false);
                files.push(AttachmentRows {
                    id: file_id.clone(),
                    label,
                    end: after.len(),
                    downloadable,
                });
            }
        });
        let mut layout = TextLayout::new(lines, columns as u16);
        layout.embedded_images = images;
        let mut metadata: Vec<_> = self.receipt.iter().cloned().collect();
        let mut reactions = Vec::new();
        for (actor, emoji) in self.message.reactions.iter().flatten() {
            if actor == &self.viewer
                && matches!(self.reaction_status, Some(ReactionStatus::Pending(_)))
            {
                continue;
            }
            if emoji.graphemes(true).count() == 1
                && !emoji.chars().any(char::is_control)
                && emoji.width() > 0
            {
                let who = if actor == &self.viewer { "you" } else { "dot" };
                reactions.push((emoji.as_str(), who));
            }
        }
        match &self.reaction_status {
            Some(ReactionStatus::Pending(spinner)) => reactions.push((spinner.glyph(), "you")),
            Some(ReactionStatus::Failed) => metadata.push("Reaction failed".into()),
            Some(ReactionStatus::Unconfirmed) => {
                metadata.push("Reaction saved · Dot delivery unconfirmed".into())
            }
            None => {}
        }
        // Only multiple reactions need participant labels.
        let reaction = match reactions.as_slice() {
            [(emoji, _)] if emoji.width() <= 2 => *emoji,
            _ => {
                metadata.extend(
                    reactions
                        .iter()
                        .map(|(emoji, who)| format!("{emoji} {who}")),
                );
                ""
            }
        };
        if !metadata.is_empty() {
            after.extend(
                textwrap::wrap(&metadata.join("  ·  "), columns)
                    .into_iter()
                    .map(|line| HyperlinkLine::new(Line::from(line.into_owned().dim()))),
            );
        }
        let clock = self
            .message
            .created_at
            .with_timezone(&Local)
            .format("%H:%M")
            .to_string();
        if self.show_time && width < 44 {
            before.insert(0, HyperlinkLine::new(Line::from(clock.clone().dim())));
        }
        for (start, _, _) in &mut layout.embedded_images {
            *start = after.len() - *start;
        }
        let body_end = before.len() + layout.row_count();
        for file in &mut files {
            file.label.start += body_end;
            file.label.end += body_end;
            file.end += body_end;
        }
        let frame = MessageFrame {
            message_id: self.message.id.clone(),
            files,
            protocol,
            cell_size,
            text_left: gutter.text_left(),
            focus_column: gutter.text_left() - gutter.rail_width,
            focus_rows: if layout.row_count() == 0 {
                0..before.len() + after.len()
            } else {
                before.len()..before.len() + layout.row_count()
            },
        };
        let nick = if outgoing {
            "you".green().bold()
        } else {
            "dot".blue().bold()
        };
        layout.with_dot_frame(width, frame, before, after, |mut rows| {
            let mut rows =
                if !reaction.is_empty() && gutter.clock_width < clock.width() + reaction.width() {
                    // Narrow rooms reserve four columns to the right of the body.
                    if let Some(row) = rows.get_mut(body_end.saturating_sub(1)) {
                        row.line.spans.push(format!("  {reaction}").into());
                    }
                    gutter.apply(rows, nick, &clock, "")
                } else {
                    gutter.apply(rows, nick, &clock, reaction)
                };
            // A contiguous chain has no extra quote or count row to click.
            if (self.quote == Some(QuoteStyle::Gutter)
                || self.reply_label == Some(ReplyLabel::Inline))
                && let Some(first) = rows.first_mut()
            {
                first
                    .hyperlinks
                    .push(crate::terminal_hyperlinks::TerminalHyperlink::dot_exchange(
                        0..gutter.text_left(),
                        &self.message.id,
                    ));
            }
            rows
        })
    }
}

pub(crate) fn receipt(message: &Message, receipt: Option<&super::transport::Receipt>) -> String {
    if let Some(receipt) = receipt.filter(|r| r.last_read_at >= message.created_at) {
        if let Some(at) = receipt.read_cursor_updated_at {
            return format!("Read {}", at.with_timezone(&Local).format("%H:%M"));
        }
        return "Read".into();
    }
    "Delivered".into()
}
#[cfg(test)]
#[path = "irc_tests.rs"]
mod tests;
