//! Render delegated and scheduled prompts with a Markdown body and attribution when available.

use super::messages::normalize_whitespace_only_hyperlink_lines;
use super::*;
use crate::markdown_render::ListSpacing;
use codex_app_server_protocol::ThreadItemPayload;

#[derive(Debug)]
pub(crate) struct DeliveredPromptCell {
    heading: String,
    markdown: String,
}

impl DeliveredPromptCell {
    pub(crate) fn new(source_thread_id: &str, markdown: String) -> Self {
        Self {
            heading: format!("Sent by Codex from task {source_thread_id}"),
            markdown,
        }
    }

    pub(crate) fn from_tool_output(item: &ThreadItemPayload) -> Option<Self> {
        if let ThreadItemPayload::FunctionCallOutput {
            kind,
            namespace,
            name,
            output,
            ..
        } = item
            && let Some(instructions) =
                codex_state::automation_instructions(*kind, namespace.as_deref(), name, output)
        {
            return Some(Self {
                heading: "Sent by scheduled task".to_string(),
                markdown: instructions.to_owned(),
            });
        }
        if let Some((source, prompt)) = crate::dynamic_tools::parse_delegated_tool_output(item) {
            return Some(Self::new(&source, prompt));
        }
        // The delegation kind alone says nothing about which thread sent it.
        let markdown = crate::dynamic_tools::marked_delegation_text(item)?.into_owned();
        Some(Self {
            heading: "Prompt".to_string(),
            markdown,
        })
    }

    fn render_lines(&self, width: u16, list_spacing: ListSpacing) -> Vec<HyperlinkLine> {
        if width == 0 {
            return Vec::new();
        }

        let body_width = width.saturating_sub(2).max(1);
        let indent = "  ";
        let mut lines = crate::terminal_hyperlinks::adaptive_wrap_hyperlink_lines(
            &[HyperlinkLine::from(self.heading.clone())],
            RtOptions::new(usize::from(width))
                .initial_indent("• ".dim().into())
                .subsequent_indent(indent.into()),
        );
        lines.extend(normalize_whitespace_only_hyperlink_lines(
            prefix_hyperlink_lines(
                crate::markdown::render_markdown_for_viewport_with_list_spacing(
                    &self.markdown,
                    body_width,
                    list_spacing,
                ),
                indent.into(),
                indent.into(),
            ),
        ));
        lines
    }
}

impl HistoryCell for DeliveredPromptCell {
    fn display_lines(&self, width: u16) -> Vec<Line<'static>> {
        visible_lines(self.display_hyperlink_lines(width))
    }

    fn display_hyperlink_lines(&self, width: u16) -> Vec<HyperlinkLine> {
        self.render_lines(width, ListSpacing::AfterMultiline)
    }

    fn retained_hyperlink_lines(&self, width: u16, _detailed: bool) -> Vec<HyperlinkLine> {
        self.render_lines(width, ListSpacing::Uniform)
    }

    fn transcript_hyperlink_lines(&self, width: u16) -> Vec<HyperlinkLine> {
        self.display_hyperlink_lines(width)
    }

    fn raw_lines(&self) -> Vec<Line<'static>> {
        std::iter::once(Line::from(self.heading.clone()))
            .chain(
                self.markdown
                    .lines()
                    .map(|line| Line::from(line.to_owned())),
            )
            .collect()
    }
}
