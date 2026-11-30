use ratatui::prelude::*;
use ratatui::style::Stylize;
use std::collections::BTreeSet;

use crate::line_truncation::line_width;
use crate::width::display_width;
use crate::wrapping::RtOptions;
use crate::wrapping::word_wrap_lines;
use std::ops::Range;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum StatusFieldId {
    Named(&'static str),
    Primary(String, Option<i64>),
    Secondary(String, Option<i64>),
    Credits(String),
    Monthly(String),
}

#[derive(Clone)]
pub(crate) struct StatusField {
    pub(crate) id: StatusFieldId,
    pub(crate) label: String,
    pub(crate) value: String,
}

/// One report row before the final line wrap. Spacers and group headings have no field.
#[derive(Clone)]
pub(super) struct ReportRow {
    pub(super) field: Option<StatusField>,
    pub(super) lines: Vec<Line<'static>>,
}

impl ReportRow {
    pub(super) fn spacer() -> Self {
        Self {
            field: None,
            lines: vec![Line::default()],
        }
    }
}

/// Each copyable field owns a contiguous range of screen lines in this layout.
#[derive(Default)]
pub(crate) struct StatusTab {
    pub(crate) lines: Vec<Line<'static>>,
    pub(crate) fields: Vec<(Range<usize>, StatusField)>,
}

#[derive(Debug, Clone)]
pub(crate) struct FieldFormatter {
    indent: &'static str,
    label_width: usize,
    value_offset: usize,
    value_indent: String,
}

impl FieldFormatter {
    pub(crate) fn from_labels<S>(
        labels: impl IntoIterator<Item = S>,
        max_label_width: usize,
        indent: &'static str,
    ) -> Self
    where
        S: AsRef<str>,
    {
        let label_width = labels
            .into_iter()
            .map(|label| display_width(label.as_ref()))
            .max()
            .unwrap_or(0)
            .min(max_label_width);
        let indent_width = display_width(indent);
        let value_offset = indent_width + label_width + 1 + 2;

        Self {
            indent,
            label_width,
            value_offset,
            value_indent: " ".repeat(value_offset),
        }
    }

    pub(super) fn row(&self, label: &'static str, spans: Vec<Span<'static>>) -> ReportRow {
        let value = spans.iter().map(|span| span.content.as_ref()).collect();
        self.row_with_value(label, spans, value)
    }

    pub(super) fn row_with_value(
        &self,
        label: &'static str,
        spans: Vec<Span<'static>>,
        value: String,
    ) -> ReportRow {
        ReportRow {
            field: Some(StatusField {
                id: StatusFieldId::Named(label),
                label: label.trim_start().into(),
                value,
            }),
            lines: vec![Line::from(self.full_spans(label, spans))],
        }
    }

    pub(super) fn wrapped_row(
        &self,
        label: &'static str,
        value: Line<'static>,
        width: usize,
    ) -> ReportRow {
        let text = value.to_string();
        let mut wrapped = word_wrap_lines([value], RtOptions::new(width.max(1))).into_iter();
        let first = wrapped.next().unwrap_or_default();
        let mut row = self.row_with_value(label, first.spans, text);
        row.lines
            .extend(wrapped.map(|line| self.continuation(line.spans)));
        row
    }

    pub(crate) fn continuation(&self, mut spans: Vec<Span<'static>>) -> Line<'static> {
        let mut all_spans = Vec::with_capacity(spans.len() + 1);
        all_spans.push(Span::from(self.value_indent.clone()).dim());
        all_spans.append(&mut spans);
        Line::from(all_spans)
    }

    pub(crate) fn value_width(&self, available_inner_width: usize) -> usize {
        available_inner_width.saturating_sub(self.value_offset)
    }

    pub(crate) fn full_spans(
        &self,
        label: &str,
        mut value_spans: Vec<Span<'static>>,
    ) -> Vec<Span<'static>> {
        let mut spans = Vec::with_capacity(value_spans.len() + 1);
        spans.push(self.label_span(label));
        spans.append(&mut value_spans);
        spans
    }

    pub(super) fn layout(
        &self,
        rows: Vec<ReportRow>,
        available_width: usize,
        indent: &'static str,
    ) -> StatusTab {
        // Keep every value, including long paths and IDs, aligned beneath its first line.
        // At widths too small for the label column, use the outer indent instead.
        let continuation = if self.value_width(available_width) > 0 {
            self.continuation(Vec::new())
        } else {
            indent.into()
        };
        let options = RtOptions::new(available_width)
            .subsequent_indent(continuation)
            .word_splitter(textwrap::WordSplitter::NoHyphenation);
        let wrap = |line: Line<'static>| {
            let wrapped = word_wrap_lines([line.clone()], options.clone());
            if wrapped
                .iter()
                .any(|line| line_width(line) > available_width)
            {
                // A wide grapheme may not fit after the continuation indent.
                word_wrap_lines(
                    [line],
                    RtOptions::new(available_width)
                        .word_splitter(textwrap::WordSplitter::NoHyphenation),
                )
            } else {
                wrapped
            }
        };
        let mut tab = StatusTab::default();
        for row in rows {
            let start = tab.lines.len();
            tab.lines.extend(row.lines.into_iter().flat_map(&wrap));
            if let Some(field) = row.field {
                tab.fields.push((start..tab.lines.len(), field));
            }
        }
        tab
    }

    fn label_span(&self, label: &str) -> Span<'static> {
        let mut buf = String::with_capacity(self.value_offset);
        buf.push_str(self.indent);

        buf.push_str(label);
        buf.push(':');

        let label_width = display_width(label);
        let padding = 2 + self.label_width.saturating_sub(label_width);
        for _ in 0..padding {
            buf.push(' ');
        }

        Span::from(buf).dim()
    }
}

pub(crate) fn push_label(labels: &mut Vec<String>, seen: &mut BTreeSet<String>, label: &str) {
    if seen.contains(label) {
        return;
    }

    let owned = label.to_string();
    seen.insert(owned.clone());
    labels.push(owned);
}
