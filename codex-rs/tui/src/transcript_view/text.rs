//! Wrapped transcript text with source positions shared by painting and selection.
//!
//! Input lines with shared source provenance belong to the same logical line. Other input
//! lines introduce hard breaks. Display wrapping and synthetic controls never enter `text`.
//! Layout offsets use `usize`; terminal coordinates are narrowed only for visible rows.
//! Disclosure controls follow their activity's source text without changing its indentation.
//! Selected hard breaks on nonempty rows highlight one trailing cell when space permits.

use std::borrow::Cow;
use std::ops::Range;
use std::sync::Arc;

#[path = "text_blocks.rs"]
pub(super) mod blocks;
#[path = "text_images.rs"]
pub(super) mod images;
#[path = "text_logical.rs"]
mod logical;

#[path = "text_tabs.rs"]
mod tabs;

use ratatui::buffer::Buffer;
use ratatui::layout::Alignment;
use ratatui::layout::Rect;
use ratatui::style::Modifier;
use ratatui::style::Style;
use ratatui::style::Stylize;
use ratatui::widgets::Paragraph;
use ratatui::widgets::Widget;
use unicode_segmentation::UnicodeSegmentation;

use crate::line_truncation::line_width;
use crate::line_truncation::truncate_line_to_width;
use crate::line_truncation::truncate_line_with_ellipsis_if_overflow;
use crate::markdown_copy::table::TableLine;
use crate::render::line_utils::line_to_borrowed;
use crate::terminal_hyperlinks::HyperlinkLine;
use crate::terminal_hyperlinks::HyperlinkParagraph;
use crate::terminal_hyperlinks::LineWrapPolicy;
use crate::terminal_hyperlinks::LogicalLineSource;
use crate::terminal_hyperlinks::ReaderLink;
use crate::terminal_hyperlinks::TerminalHyperlink;
use crate::terminal_hyperlinks::bidi;
use crate::terminal_hyperlinks::remap_source_wrapped_line;
use crate::width::display_width;
use crate::wrapping::RtOptions;
use crate::wrapping::WrappedLine;
use crate::wrapping::adaptive_wrap_line_to_width;
use crate::wrapping::word_wrap_line_with_source;
use logical::LogicalLine;
use logical::logical_lines;
use ratatui::text::Line;

/// One cell's logical text and its width-dependent display rows.
pub(crate) struct TextLayout {
    blocks: std::sync::OnceLock<blocks::BlockIndex>,
    pub(super) image: Option<std::sync::Arc<crate::transcript_image::TranscriptImage>>,
    pub(super) tool_image: Option<Box<super::image_requests::Request>>,
    pub(super) image_left_aligned: bool,
    pub(super) has_markdown_images: bool,
    inline_images: Vec<images::InlineImage>,
    // Embedded images occupy presentation rows. Their distance from the end
    // stays fixed when a leading separator or disclosure is inserted.
    pub(crate) embedded_images: Vec<(usize, u16, Arc<crate::transcript_image::TranscriptImage>)>,
    dot_source: Option<Arc<dyn crate::history_cell::HistoryCell>>,
    pub(super) dot_frame: Option<crate::dot::irc::MessageFrame>,
    logical: Vec<LogicalLine>,
    text: String,
    rows: Vec<TextRow>,
    pub(super) mapping_bytes: usize,
    pub(super) width: u16,
    pub(super) separated: bool,
    pub(super) disclosure: bool,
    // The nested command shares this header. Keep its ID and label out of selectable text.
    pub(super) first_command: Option<(String, String)>,
    leading_blank_hidden: bool,
    disclosure_control: Option<DisclosureControl>,
}

#[derive(Clone, Copy, PartialEq)]
enum DisclosureAnchor {
    Activity(usize),
    Turn,
}

struct DisclosureControl {
    anchor: DisclosureAnchor,
    label: String,
    row: usize,
}

struct TextRow {
    markdown_reply: Option<crate::style::ReplyColors>,
    visual: Option<Box<bidi::VisualRow>>,
    line: HyperlinkLine,
    source: Range<usize>,
    /// Source offset at the logical line end; absent on soft wraps and synthetic rows.
    line_end: Option<usize>,
    content_width: u16,
    first_column: usize,
    prefix_columns: usize,
    marker_only: bool,
    tabs: tabs::TabStops,
}

impl TextRow {
    fn painted_line(&self) -> &HyperlinkLine {
        self.visual
            .as_ref()
            .map_or(&self.line, |visual| &visual.line)
    }
}

pub(super) struct TableCellHit {
    table: Arc<[&'static str]>,
    pub(super) endpoint: TableEndpoint,
    line: Range<usize>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct TableEndpoint {
    pub(super) cell: (usize, usize),
    pub(super) record_row: Option<usize>,
}

impl TableEndpoint {
    pub(super) fn display_row(self) -> usize {
        self.record_row.unwrap_or(self.cell.0)
    }

    pub(super) fn is_header_row_with(self, other: Self) -> bool {
        self.cell.0 == 0 && other.cell.0 == 0 && self.record_row == other.record_row
    }
}

impl TableCellHit {
    fn new(table: &TableLine, cell: (usize, usize), line: Range<usize>) -> Self {
        Self {
            table: Arc::clone(&table.table),
            endpoint: TableEndpoint {
                cell,
                record_row: table.record_row,
            },
            line,
        }
    }

    pub(super) fn same_table(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.table, &other.table)
    }
}

impl TextLayout {
    pub(super) fn copy_block_ranges(&self) -> Vec<(Range<usize>, &'static str, Option<String>)> {
        let mut ranges = Vec::new();
        for (label, code) in [("Code block", true), ("Blockquote", false)] {
            let mut active: Option<(Range<usize>, Option<std::sync::Arc<str>>)> = None;
            let mut offset = 0;
            for line in &self.logical {
                let end = offset + line.origin.range.len();
                let metadata = line.origin.copy.as_deref();
                let matches = metadata.is_some_and(|copy| {
                    if code {
                        copy.code || copy.code_source.is_some()
                    } else {
                        copy.prefix.contains('>')
                    }
                });
                if matches {
                    let source = metadata.and_then(|copy| {
                        if code {
                            copy.code_source.as_ref()
                        } else {
                            copy.quote_source.as_ref()
                        }
                    });
                    // Shared source identity survives wrapping and separates adjacent blocks,
                    // including equal payloads. A list marker can precede the first source row.
                    if let Some(source) = source
                        && active
                            .as_ref()
                            .and_then(|(_, retained)| retained.as_ref())
                            .is_some_and(|retained| !std::sync::Arc::ptr_eq(retained, source))
                        && let Some((range, retained)) = active.take()
                    {
                        ranges.push((range, label, retained.map(|source| source.to_string())));
                    }
                    let (range, retained) = active.get_or_insert((offset..end, None));
                    range.end = end;
                    if retained.is_none() {
                        *retained = source.cloned();
                    }
                } else if let Some((range, source)) = active.take() {
                    ranges.push((range, label, source.map(|source| source.to_string())));
                }
                offset = end + 1;
            }
            if let Some((range, source)) = active {
                ranges.push((range, label, source.map(|source| source.to_string())));
            }
        }
        ranges.retain(|(range, _, _)| {
            self.text
                .get(range.clone())
                .is_some_and(|text| !text.trim().is_empty())
        });
        ranges
    }

    pub(crate) fn new(lines: Vec<HyperlinkLine>, width: u16) -> Self {
        let logical = logical_lines(&lines);
        Self::from_logical(logical, width)
    }

    /// Freeze the exact painted rows of a plain-text viewport, including tab stops.
    /// Trim the selectable source so word and keyboard selection stay inside the viewport.
    pub(crate) fn visible_plaintext(mut self, start: usize, height: u16) -> Self {
        if start == 0 && self.rows.len() <= usize::from(height) {
            return self;
        }
        self.rows.truncate(start + usize::from(height));
        self.rows.drain(..start.min(self.rows.len()));
        let from = self.rows.first().map_or(0, |row| row.source.start);
        let to = self.rows.last().map_or(from, |row| row.source.end);
        self.text = self.text[from..to].to_owned();
        let lines = self
            .text
            .split('\n')
            .map(|line| line.to_owned().into())
            .collect::<Vec<_>>();
        self.logical = logical_lines(&lines);
        for row in &mut self.rows {
            row.source = row.source.start - from..row.source.end - from;
            row.line_end = row.line_end.map(|end| end.min(to) - from);
        }
        self
    }

    /// Reflow the same displayed content revision, retaining styles, links and disclosure label.
    pub(super) fn rewrap(&self, width: u16) -> Self {
        self.reflow(width, self.inline_images.clone())
    }

    pub(super) fn for_search(self: Arc<Self>) -> Arc<Self> {
        if self.inline_images.is_empty() {
            self
        } else {
            Arc::new(self.reflow(self.width, Vec::new()))
        }
    }

    fn reflow(&self, width: u16, images: Vec<images::InlineImage>) -> Self {
        let mut layout = self
            .dot_source
            .as_ref()
            .and_then(|cell| {
                let frame = self.dot_frame.as_ref()?;
                Self::from_dot_source(cell, width, frame.protocol, frame.cell_size)
            })
            .unwrap_or_else(|| Self::from_logical(self.logical.clone(), width));
        layout.has_markdown_images = self.has_markdown_images;
        images::place(&mut layout, images);
        layout.first_command.clone_from(&self.first_command);
        if let Some(control) = &self.disclosure_control {
            layout = layout.with_control(control.label.clone(), control.anchor);
        }
        layout.image = self.image.clone();
        layout.tool_image = self.tool_image.clone();
        layout.image_left_aligned = self.image_left_aligned;
        if self.leading_blank_hidden {
            layout = layout.without_leading_blank_row();
        }
        if self.separated {
            layout.with_leading_separator()
        } else {
            layout
        }
    }

    pub(super) fn fenced_offsets(&self) -> Vec<usize> {
        self.logical_sources()
            .filter_map(|(start, origin)| {
                origin
                    .copy
                    .as_ref()
                    .is_some_and(|copy| copy.fenced_code || copy.code_source.is_some())
                    .then_some(start)
            })
            .collect()
    }

    pub(super) fn is_fenced_range(offsets: &[usize], range: &Range<usize>) -> bool {
        offsets
            .get(offsets.partition_point(|offset| *offset < range.start))
            .is_some_and(|offset| *offset <= range.end)
    }

    /// Append a clipped interaction row outside the copied and searched source text.
    pub(super) fn with_disclosure_control(self, label: String) -> Self {
        let source_offset = self.text.len();
        self.with_disclosure_control_at(label, source_offset)
    }

    /// Place a control after an activity, before any following auxiliary source text.
    pub(super) fn with_disclosure_control_at(self, label: String, source_offset: usize) -> Self {
        self.with_control(label, DisclosureAnchor::Activity(source_offset))
    }

    pub(super) fn with_turn_disclosure(self, label: String) -> Self {
        self.with_control(label, DisclosureAnchor::Turn)
    }

    pub(super) fn is_turn_disclosure(&self) -> bool {
        self.disclosure_control
            .as_ref()
            .is_some_and(|control| control.anchor == DisclosureAnchor::Turn)
    }

    fn with_control(mut self, label: String, anchor: DisclosureAnchor) -> Self {
        if label.is_empty() {
            return self;
        }
        if let Some(control) = self.disclosure_control.take() {
            self.rows.remove(control.row);
            if control.anchor == DisclosureAnchor::Turn {
                self.rows.remove(control.row - 1);
            }
        }
        let source_offset = match anchor {
            DisclosureAnchor::Activity(offset) => {
                self.text.floor_char_boundary(offset.min(self.text.len()))
            }
            DisclosureAnchor::Turn => self.text.len(),
        };
        let mut control_row = self
            .rows
            .iter()
            .rposition(|row| row.source.end <= source_offset)
            .map_or(/*default*/ 0, |row| row + 1);
        let indent = match anchor {
            DisclosureAnchor::Activity(_) => usize::from(self.width / 4).min(/*other*/ 4),
            DisclosureAnchor::Turn => {
                self.insert_presentation_row(
                    control_row,
                    source_offset,
                    /*indent*/ 0,
                    Line::default(),
                );
                control_row += 1;
                0
            }
        };
        let line = truncate_line_to_width(
            Line::from(format!("{}{label}", " ".repeat(indent))).dim(),
            usize::from(self.width),
        );
        self.insert_presentation_row(control_row, source_offset, indent, line);
        if let Some((_, command)) = &self.first_command {
            let line = truncate_line_with_ellipsis_if_overflow(
                Line::from(format!("      {command}")).dim(),
                usize::from(self.width),
            );
            self.insert_presentation_row(control_row + 1, source_offset, /*indent*/ 6, line);
        }
        self.disclosure = true;
        self.disclosure_control = Some(DisclosureControl {
            anchor,
            label,
            row: control_row,
        });
        self
    }

    /// Add visual spacing between entries without changing any source position.
    pub(super) fn with_leading_separator(mut self) -> Self {
        if !self.separated {
            self = self.with_leading_spacer();
            self.separated = !self.rows.is_empty();
        }
        self
    }

    /// Hide one leading blank row without changing selectable source offsets.
    pub(super) fn without_leading_blank_row(mut self) -> Self {
        if self
            .rows
            .first()
            .is_some_and(|row| line_width(&row.line.line) == 0)
        {
            self.rows.remove(/*index*/ 0);
            self.leading_blank_hidden = true;
            if let Some(control) = &mut self.disclosure_control {
                control.row = control.row.saturating_sub(/*rhs*/ 1);
            }
        }
        self
    }

    /// Reserve one presentation-only row before existing spacing and source text.
    pub(super) fn with_leading_spacer(mut self) -> Self {
        if !self.rows.is_empty() {
            self.insert_presentation_row(
                /*index*/ 0,
                /*offset*/ 0,
                /*indent*/ 0,
                Line::default(),
            );
            if let Some(control) = &mut self.disclosure_control {
                control.row += 1;
            }
        }
        self
    }

    fn insert_presentation_row(
        &mut self,
        index: usize,
        offset: usize,
        indent: usize,
        line: Line<'static>,
    ) {
        self.rows.insert(
            index,
            TextRow {
                markdown_reply: None,
                visual: None,
                line: HyperlinkLine::from(line),
                source: offset..offset,
                line_end: None,
                content_width: self.width,
                first_column: indent,
                prefix_columns: indent,
                marker_only: false,
                tabs: tabs::TabStops::default(),
            },
        );
    }

    /// Source text between adjacent retained fragments; distinct logical lines have a hard break.
    pub(super) fn separator_after(&self, next: &Self) -> &str {
        if let Some(previous) = self.logical.last()
            && let Some(next) = next.logical.first()
            && std::sync::Arc::ptr_eq(&previous.origin.text, &next.origin.text)
            && let Some(gap) = previous
                .origin
                .text
                .get(previous.origin.range.end..next.origin.range.start)
        {
            gap
        } else {
            "\n"
        }
    }

    fn logical_sources(&self) -> impl Iterator<Item = (usize, &LogicalLineSource)> {
        self.logical.iter().scan(0, |offset, line| {
            let start = *offset;
            *offset += line.origin.range.len() + 1;
            Some((start, &line.origin))
        })
    }

    /// Find the nearest source at or before the line. One input line can produce
    /// several logical rows, for example when a table is laid out as records.
    pub(super) fn markdown_rows(&self, line_end: usize) -> std::ops::RangeInclusive<usize> {
        let mut best = None;
        let (mut first, mut last) = (0, 0);
        for (offset, source) in self.logical_sources() {
            let Some(copy) = &source.copy else { continue };
            let body = copy.table.as_ref().and_then(|table| {
                table
                    .source_fragments()
                    .filter_map(|(_, cell)| cell.copy.as_ref()?.document_start)
                    .max()
            });
            // A record label and its value can share a row. For a jump to the
            // header, use that first label without selecting the entire table.
            let Some(start) = body
                .filter(|&start| start < line_end)
                .or(copy.document_start)
            else {
                continue;
            };
            if start >= line_end {
                continue;
            }
            if best.is_none_or(|previous| start > previous) {
                best = Some(start);
                first = offset;
            } else if best != Some(start)
                || body.is_some_and(|pos| pos >= line_end)
                // Narrow records interleave values from one source row with repeated labels.
                || (offset != last + 1 && (body != best || body == copy.document_start))
            {
                continue;
            }
            last = offset + source.range.len();
        }
        self.row_for_offset(first)..=self.row_for_offset(last)
    }

    pub(super) fn table_cell_at(
        &self,
        row: usize,
        column: u16,
        offset: usize,
    ) -> Option<TableCellHit> {
        let display_row = self.rows.get(row)?;
        if usize::from(column) < display_row.first_column {
            return None;
        }
        let (position, origin) = self
            .logical_sources()
            .find(|(start, source)| (*start..=*start + source.range.len()).contains(&offset))?;
        let table = origin.copy.as_ref()?.table.as_ref()?;
        // The grid omits trailing blanks on short continuations. Recover the pointer's
        // distance into that padding without introducing spaces into the logical text.
        let trailing = if offset != display_row.source.end {
            0
        } else if display_row.line_end == Some(offset) {
            column.saturating_sub(self.column_for_offset_on_row(row, offset))
        } else {
            return None;
        };
        let byte = origin.range.start + offset - position;
        let column = if display_row.visual.is_some()
            && let Some(width) = table.rtl_width
        {
            // In a mirrored grid, omitted cells occupy the visual left margin.
            width.checked_sub(usize::from(column) - display_row.first_column + 1)?
        } else {
            display_width(&origin.text[..byte]) + usize::from(trailing)
        };
        let cell = table.cell_at(byte + usize::from(trailing), column)?;
        Some(TableCellHit::new(
            table,
            cell,
            position..position + origin.range.len(),
        ))
    }

    pub(super) fn table_cell_at_offset(
        &self,
        offset: usize,
        cell: (usize, usize),
    ) -> Option<TableCellHit> {
        let (start, source) = self
            .logical_sources()
            .find(|(start, source)| (*start..=*start + source.range.len()).contains(&offset))?;
        let table = source.copy.as_ref()?.table.as_ref()?;
        Some(TableCellHit::new(
            table,
            cell,
            start..start + source.range.len(),
        ))
    }

    /// Locate a logical cell in the current presentation. A missing trailing grid cell
    /// uses its display column on the first line of the row.
    pub(super) fn table_cell_position(
        &self,
        current: &TableCellHit,
        cell: (usize, usize),
    ) -> Option<(usize, Option<u16>)> {
        let (row, column) = cell;
        let mut padding = None;
        for (start, source) in self.logical_sources() {
            let Some(table) = source.copy.as_ref().and_then(|copy| copy.table.as_ref()) else {
                continue;
            };
            if !Arc::ptr_eq(&table.table, &current.table) {
                continue;
            }
            if row == 0
                && current.endpoint.cell.0 == 0
                && table.record_row != current.endpoint.record_row
            {
                continue;
            }
            let range = table.cell_range(&(row..=row), &(column..=column));
            let position = range.and_then(|range| {
                if range.is_empty() && source.range.is_empty() {
                    // Stacked records discard the indentation of blank values.
                    let padding = display_width(&source.text[..range.start]);
                    Some((start, u16::try_from(padding).ok()))
                } else if range.start <= source.range.end && range.end >= source.range.start {
                    Some((start + range.start.saturating_sub(source.range.start), None))
                } else {
                    None
                }
            });
            if let Some(position) = position {
                return Some(position);
            }
            if padding.is_none()
                && let Some(column) = table.grid_cell_column(row, column)
                && let Some(display_row) = self.rows.get(self.row_for_offset(start))
            {
                let first_column = display_row.first_column;
                let source_prefix = display_width(&source.text[..source.range.start]);
                let column = first_column + column.saturating_sub(source_prefix);
                padding = Some((
                    start + source.range.len(),
                    Some(u16::try_from(column).unwrap_or(u16::MAX)),
                ));
            }
        }
        padding
    }

    pub(super) fn is_table_row(&self, row: usize, offset: usize, hit: &TableCellHit) -> bool {
        self.rows
            .get(row)
            .is_some_and(|row| row.source.start <= offset && offset <= row.source.end)
            && self.logical_sources().any(|(start, source)| {
                (start..=start + source.range.len()).contains(&offset)
                    && source
                        .copy
                        .as_ref()
                        .and_then(|copy| copy.table.as_ref())
                        .is_some_and(|table| Arc::ptr_eq(&table.table, &hit.table))
            })
    }

    /// One span per logical line. Repeated labels contribute only from selected records.
    pub(super) fn table_selection_ranges(
        &self,
        anchor: &TableCellHit,
        head: &TableCellHit,
    ) -> Vec<Range<usize>> {
        let (row, col) = anchor.endpoint.cell;
        let (head_row, head_col) = head.endpoint.cell;
        let first = anchor
            .endpoint
            .display_row()
            .min(head.endpoint.display_row());
        let last = anchor
            .endpoint
            .display_row()
            .max(head.endpoint.display_row());
        let records = first..=last;
        let rows = if anchor.endpoint.is_header_row_with(head.endpoint) {
            0..=0
        } else if row == 0 || head_row == 0 {
            0..=last
        } else {
            records.clone()
        };
        let columns = col.min(head_col)..=col.max(head_col);
        let mut ranges = Vec::new();
        for (start, source) in self.logical_sources() {
            let fragment = source
                .copy
                .as_ref()
                .and_then(|copy| copy.table.as_ref())
                .filter(|line| Arc::ptr_eq(&line.table, &anchor.table))
                .filter(|line| {
                    line.record_row
                        .is_none_or(|record| records.contains(&record))
                })
                .and_then(|line| line.cell_range(&rows, &columns))
                .map(|range| range.start.max(source.range.start)..range.end.min(source.range.end));
            if let Some(fragment) = fragment.filter(|range| range.start <= range.end) {
                ranges.push(
                    start + fragment.start - source.range.start
                        ..start + fragment.end - source.range.start,
                );
            }
        }
        if ranges.is_empty() {
            // A rectangle can consist entirely of cells omitted after the last visible value.
            ranges.push(anchor.line.end..anchor.line.end);
        }
        ranges
    }

    pub(super) fn table_cell_on_row(
        &self,
        ranges: &[Range<usize>],
        row: usize,
    ) -> Option<Range<usize>> {
        table_cell_intersection(ranges, &self.rows.get(row)?.source)
    }

    pub(super) fn table_word_fragments<'a>(
        &'a self,
        ranges: &'a [Range<usize>],
    ) -> impl Iterator<Item = (&'a str, Range<usize>, usize)> {
        self.logical_sources()
            .filter_map(move |(start, source)| {
                let table = source.copy.as_ref()?.table.as_ref()?;
                let selection =
                    table_cell_intersection(ranges, &(start..start + source.range.len()))?;
                let display = source.range.start + selection.start - start
                    ..source.range.start + selection.end - start;
                Some((table, display, start, source.range.start))
            })
            .flat_map(|(table, display, start, source_start)| {
                table.source_fragments().filter_map(move |(output, cell)| {
                    let first = display.start.max(output.start);
                    let last = display.end.min(output.end);
                    (first < last).then(|| {
                        (
                            cell.text.as_ref(),
                            cell.range.start + first - output.start
                                ..cell.range.start + last - output.start,
                            start + first - source_start,
                        )
                    })
                })
            })
    }

    /// A drag includes the glyph under the pointer. Padding snaps to the nearest text edge.
    pub(super) fn table_cell_pointer_range(
        &self,
        ranges: &[Range<usize>],
        row: usize,
        offset: usize,
    ) -> Range<usize> {
        let limits = self
            .table_cell_on_row(ranges, row)
            .unwrap_or_else(|| ranges[0].start..ranges[ranges.len() - 1].end);
        offset.clamp(limits.start, limits.end)
            ..self
                .after_cursor_grapheme(row, offset)
                .clamp(limits.start, limits.end)
    }

    /// A nonempty set of cell ranges limits copying to those spans.
    pub(super) fn copy_lines(
        &self,
        range: Range<usize>,
        separator: &str,
        cell_ranges: &[Range<usize>],
        output: &mut Vec<crate::markdown_copy::SelectedLine>,
    ) {
        for (offset, source) in self.logical_sources() {
            let end = offset + source.range.len();
            if range.start <= end && range.end >= offset {
                let mut selected = range.start.max(offset)..range.end.min(end);
                if !cell_ranges.is_empty() {
                    selected = match table_cell_intersection(cell_ranges, &selected) {
                        Some(fragment) => fragment,
                        None => continue,
                    };
                }
                crate::markdown_copy::SelectedLine::append(
                    output,
                    source.clone(),
                    source.range.start + selected.start - offset
                        ..source.range.start + selected.end - offset,
                    if offset == 0 { separator } else { "\n" },
                );
            }
        }
    }
    pub(super) fn from_dot_source(
        cell: &Arc<dyn crate::history_cell::HistoryCell>,
        width: u16,
        protocol: Option<crate::pets::ImageProtocol>,
        cell_size: Option<(u32, u32)>,
    ) -> Option<Self> {
        let message = crate::dot::irc::DotMessageCell::from_cell(cell.as_ref())?;
        let mut layout = message.layout(width, protocol, cell_size);
        layout.dot_source = Some(Arc::clone(cell));
        Some(layout)
    }

    pub(crate) fn into_dot_lines(self) -> Vec<HyperlinkLine> {
        self.rows.into_iter().map(|row| row.line).collect()
    }

    /// Add the gutter and metadata to already wrapped rows. Preserve the body's byte
    /// ranges and Markdown prefixes so selection, search and reflow use the same text.
    pub(crate) fn with_dot_frame(
        mut self,
        width: u16,
        frame: crate::dot::irc::MessageFrame,
        mut before: Vec<HyperlinkLine>,
        after: Vec<HyperlinkLine>,
        decorate: impl FnOnce(Vec<HyperlinkLine>) -> Vec<HyperlinkLine>,
    ) -> Self {
        let before_len = before.len();
        before.extend(
            self.rows
                .iter_mut()
                .map(|row| std::mem::take(&mut row.line)),
        );
        before.extend(after);
        let mut body = self.rows.into_iter();
        self.rows = decorate(before)
            .into_iter()
            .enumerate()
            .map(|(i, mut line)| {
                line.line =
                    crate::line_truncation::truncate_line_to_width(line.line, usize::from(width));
                line.clip_hyperlinks_to_width(usize::from(width));
                if i >= before_len
                    && let Some(mut row) = body.next()
                {
                    row.line = line;
                    row.content_width = width;
                    row.first_column += frame.text_left;
                    row.prefix_columns += frame.text_left;
                    row
                } else {
                    let edge = if i < before_len { 0 } else { self.text.len() };
                    TextRow {
                        markdown_reply: None,
                        visual: None,
                        line,
                        source: edge..edge,
                        line_end: None,
                        content_width: width,
                        first_column: 0,
                        prefix_columns: 0,
                        marker_only: false,
                        tabs: Default::default(),
                    }
                }
            })
            .collect();
        self.dot_frame = Some(frame);
        self.width = width;
        self
    }

    pub(super) fn text(&self) -> &str {
        &self.text
    }

    pub(crate) fn row_count(&self) -> usize {
        // Images occupy visual space, but have no searchable or selectable text rows.
        self.text_row_count()
            + self
                .visible_image()
                .map_or(0, |image| usize::from(image.rows))
    }

    pub(super) fn text_row_count(&self) -> usize {
        self.rows.len()
    }

    pub(super) fn visible_image(
        &self,
    ) -> Option<&std::sync::Arc<crate::transcript_image::TranscriptImage>> {
        // LayoutCache drops these layouts when the frame's cell size changes.
        self.image
            .as_ref()
            .filter(|image| image.columns + 2 <= self.width)
    }

    /// A control label is visible activity even when its selectable source is empty.
    pub(super) fn activity_content(&self) -> (&str, Option<&str>) {
        (
            self.text(),
            self.disclosure_control
                .as_ref()
                .map(|control| control.label.as_str()),
        )
    }

    pub(super) fn disclosure_row(&self) -> Option<usize> {
        self.disclosure_control.as_ref().map(|control| control.row)
    }

    pub(super) fn disclosure_columns(&self, index: usize) -> Range<u16> {
        let Some(row) = self.rows.get(index) else {
            return 0..0;
        };
        let end = line_width(&row.line.line).min(usize::from(self.width)) as u16;
        let start = row.first_column as u16;
        start.min(end)..end
    }

    /// Paint visible rows, including inherited styles on empty rows and trailing columns.
    pub(crate) fn render(&self, area: Rect, buf: &mut Buffer, start_row: usize) {
        for (screen_row, row) in self.visible_rows(area, start_row) {
            let mut row_area =
                Rect::new(area.x, area.y + screen_row, area.width, /*height*/ 1);
            // Selection and Find can keep this layout across palette changes.
            let colors = row
                .markdown_reply
                .as_ref()
                .filter(|_| crate::style::ReplyColors::enabled());
            let line = row.painted_line();
            let visual = row.visual.as_deref();
            let source = || &self.text[row.source.clone()];
            // The layout has already wrapped each row. Only links need the paragraph's
            // projection into terminal columns.
            if line.hyperlinks.is_empty() {
                let mut text = line_to_borrowed(&line.line);
                if let Some(colors) = colors {
                    colors.apply(&mut text, visual, source());
                }
                buf.set_style(row_area, text.style);
                row_area.width = row.content_width;
                Paragraph::new(text).render(row_area, buf);
            } else {
                let mut line = Cow::Borrowed(line);
                if let Some(colors) = colors {
                    colors.apply(&mut line.to_mut().line, visual, source());
                }
                buf.set_style(row_area, line.line.style);
                row_area.width = row.content_width;
                HyperlinkParagraph::new(std::slice::from_ref(line.as_ref()), line.line.style)
                    .render(row_area, buf);
            }
        }
    }

    /// Resolve a cell coordinate to a grapheme boundary, clamping padding to the row's text.
    pub(super) fn position_at(&self, row: usize, column: u16) -> usize {
        if let Some(end) = images::label_end_at(self, row, column) {
            return end;
        }
        let Some(row) = self.rows.get(row) else {
            return self.text.len();
        };
        let mut current_column = row.first_column;
        for (offset, grapheme) in
            self.text[row.source.clone()].grapheme_indices(/*is_extended*/ true)
        {
            current_column += row.tabs.grapheme_width(offset, grapheme);
            if usize::from(column) < current_column {
                return row.source.start + offset;
            }
        }
        row.source.end
    }

    pub(super) fn visual_margin(&self, row: usize, column: u16) -> Option<Alignment> {
        let row = self.rows.get(row)?;
        let width = row.visual.as_ref()?.offsets.len();
        let column = usize::from(column);
        if column < row.first_column {
            Some(Alignment::Left)
        } else {
            (column >= row.first_column + width).then_some(Alignment::Right)
        }
    }

    /// A reordered row has no single logical boundary between adjacent visual runs.
    /// Include both endpoint graphemes on drag, clamping padding to the nearest glyph.
    pub(super) fn visual_hit(&self, row: usize, column: u16) -> Option<Range<usize>> {
        let row = self.rows.get(row)?;
        let offsets = &row.visual.as_ref()?.offsets;
        let column = usize::from(column).saturating_sub(row.first_column);
        let bytes = offsets.get(column).or_else(|| offsets.last())?;
        Some(row.source.start + bytes.start..row.source.start + bytes.end)
    }

    /// Selection is contiguous in source order. At a direction change the glyphs
    /// between the endpoints can extend beyond both endpoints in the source.
    /// Missing endpoints lie in a different entry. On different rows the sweep
    /// extends to the right edge of the first row and from the left edge of the last.
    pub(super) fn visual_selection(
        &self,
        start: Option<usize>,
        end: Option<usize>,
    ) -> Range<usize> {
        let mut range = start.unwrap_or(0)..end.unwrap_or(self.text.len());
        if range.is_empty() {
            return range;
        }
        let last = end.and_then(|end| end.checked_sub(1));
        let swept = |offset| {
            let row = self.rows.get(self.row_for_offset(offset))?;
            let offsets = &row.visual.as_ref()?.offsets;
            let column = |offset: usize| {
                let offset = offset.checked_sub(row.source.start)?;
                offsets.iter().position(|bytes| bytes.contains(&offset))
            };
            let from = start.and_then(column).unwrap_or(0);
            let to = last
                .and_then(column)
                .unwrap_or(offsets.len().checked_sub(1)?);
            let cells = &offsets[from.min(to)..=from.max(to)];
            if cells.len() == offsets.len() {
                return Some(row.source.clone());
            }
            let start = cells.iter().map(|bytes| bytes.start).min()?;
            let end = cells.iter().map(|bytes| bytes.end).max()?;
            Some(row.source.start + start..row.source.start + end)
        };
        if let Some(first) = start.and_then(swept) {
            range.start = range.start.min(first.start);
        }
        if let Some(last) = last.and_then(swept) {
            range.end = range.end.max(last.end);
        }
        range
    }

    /// Resolve a keyboard caret to a grapheme start while leaving truly empty rows blank.
    pub(super) fn cursor_position_at(&self, row: usize, column: u16) -> usize {
        if let Some(bytes) = self.visual_hit(row, column) {
            return bytes.start;
        }
        let offset = self.position_at(row, column);
        let Some(row) = self.rows.get(row) else {
            return offset;
        };
        if row.source.start == row.source.end || offset < row.source.end {
            return offset;
        }
        self.text[row.source.clone()]
            .grapheme_indices(/*is_extended*/ true)
            .next_back()
            .map_or(row.source.start, |(offset, _)| row.source.start + offset)
    }

    /// Return the first selectable source grapheme on a display row, excluding synthetic rows.
    pub(super) fn first_cursor_position(&self, row: usize) -> Option<usize> {
        let row = self.rows.get(row)?;
        if row.marker_only {
            return Some(row.source.start);
        }
        self.text[row.source.clone()]
            .grapheme_indices(/*is_extended*/ true)
            .next()
            .map(|(offset, _)| row.source.start + offset)
    }

    /// Whether a source grapheme is actually painted on a display row.
    pub(super) fn is_cursor_position(&self, offset: usize) -> bool {
        self.rows.iter().any(|row| row.source.contains(&offset))
    }

    /// Advance one grapheme inside the caret's display row without crossing an empty row.
    pub(super) fn after_cursor_grapheme(&self, row: usize, offset: usize) -> usize {
        let Some(row) = self.rows.get(row) else {
            return offset;
        };
        if row.source.start == row.source.end {
            return offset;
        }
        let offset = self
            .text
            .floor_char_boundary(offset.clamp(row.source.start, row.source.end));
        offset
            + self.text[offset..row.source.end]
                .graphemes(/*is_extended*/ true)
                .next()
                .map_or(/*default*/ 0, str::len)
    }

    pub(super) fn reading_row(&self, offset: usize, bias: isize) -> usize {
        let row = self.row_for_offset(offset);
        let target = row.saturating_add_signed(bias.saturating_neg());
        // A resize may briefly replace several rows at one offset with a single label.
        if bias > 0 && !self.inline_images.is_empty() {
            let first = self.rows.partition_point(|r| r.source.start < offset);
            return target.max(first.min(row));
        }
        target.min(self.row_count().saturating_sub(/*rhs*/ 1))
    }

    /// Find the display row containing a source position, including omitted wrapping whitespace.
    pub(super) fn row_for_offset(&self, offset: usize) -> usize {
        // Filename and preview rows share the end-of-body offset. Anchor that
        // offset before the files so late pixels grow down from the label.
        if offset >= self.text.len()
            && let Some(frame) = &self.dot_frame
            && let Some(first) = frame.files.first()
        {
            return (usize::from(self.separated) + first.label.start).saturating_sub(1);
        }
        if self.visible_image().is_some() && offset >= self.text.len() {
            return self.row_count().saturating_sub(1);
        }
        let before_control = if let Some(control_row) = self.disclosure_row() {
            let after_control = &self.rows[control_row + 1..];
            let matching_rows = after_control.partition_point(|row| row.source.start <= offset);
            if matching_rows > 0 {
                return control_row + matching_rows;
            }
            control_row
        } else {
            self.rows.len()
        };
        self.rows[..before_control]
            .partition_point(|row| row.source.start <= offset)
            .saturating_sub(/*rhs*/ 1)
    }

    pub(super) fn column_for_offset(&self, offset: usize) -> u16 {
        self.column_for_offset_on_row(self.row_for_offset(offset), offset)
    }

    /// Resolve a source position within a specific display row when offsets are shared.
    pub(super) fn column_for_offset_on_row(&self, row: usize, offset: usize) -> u16 {
        let Some(row) = self.rows.get(row) else {
            return 0;
        };
        let offset = self
            .text
            .floor_char_boundary(offset.clamp(row.source.start, row.source.end));
        if let Some(visual) = &row.visual {
            let column = visual
                .offsets
                .iter()
                .position(|bytes| bytes.contains(&(offset - row.source.start)))
                .unwrap_or(visual.offsets.len());
            return (row.first_column + column).min(usize::from(self.width)) as u16;
        }
        let column = row.first_column
            + row.tabs.column_for_offset(
                display_width(&self.text[row.source.start..offset]),
                offset - row.source.start,
            );
        column.min(usize::from(self.width)) as u16
    }

    /// Highlight source graphemes only, leaving alignment and viewport padding untouched.
    pub(super) fn highlight(
        &self,
        range: Range<usize>,
        area: Rect,
        buf: &mut Buffer,
        start_row: usize,
    ) {
        for (screen_row, row) in self.visible_rows(area, start_row) {
            // ReplyColors always underlines reversed code. Keep hits distinct
            // from it whether the match lands on prose or on code.
            let mut highlight = Style::default().reversed();
            if row.markdown_reply.is_some() && crate::style::ReplyColors::enabled() {
                highlight = highlight.not_underlined();
            }
            if let Some(visual) = &row.visual {
                for (column, bytes) in visual.offsets.iter().enumerate() {
                    let x = row.first_column + column;
                    if x < usize::from(row.content_width)
                        && row.source.start + bytes.start < range.end
                        && row.source.start + bytes.end > range.start
                    {
                        buf[(area.x + x as u16, area.y + screen_row)].set_style(highlight);
                    }
                }
                continue;
            }
            let mut column = row.first_column;
            for (offset, grapheme) in
                self.text[row.source.clone()].grapheme_indices(/*is_extended*/ true)
            {
                let start = row.source.start + offset;
                let width = row.tabs.grapheme_width(offset, grapheme);
                if start < range.end && start + grapheme.len() > range.start {
                    for selected_column in
                        column..(column + width).min(usize::from(row.content_width))
                    {
                        buf[(area.x + selected_column as u16, area.y + screen_row)]
                            .set_style(highlight);
                    }
                }
                column += width;
            }
        }
    }

    /// Mark selected hard breaks on nonempty rows, including a copied separator to `next`.
    pub(super) fn highlight_selection(
        &self,
        range: Range<usize>,
        next: Option<&Self>,
        area: Rect,
        buf: &mut Buffer,
        start_row: usize,
    ) {
        self.highlight(range.clone(), area, buf, start_row);
        for (screen_row, row) in self.visible_rows(area, start_row) {
            if row.source.is_empty() {
                continue;
            }
            let Some(end) = row.line_end else { continue };
            let selected = range.contains(&end)
                || (end == self.text.len()
                    && next.is_some_and(|next| self.separator_after(next).contains('\n')));
            let column = row.first_column
                + row.tabs.column_for_offset(
                    display_width(&self.text[row.source.clone()]),
                    row.source.len(),
                );
            if selected && column < usize::from(self.width) {
                buf[(area.x + column as u16, area.y + screen_row)]
                    .set_style(Style::default().add_modifier(Modifier::REVERSED));
            }
        }
    }

    pub(super) fn underline_agent_links(&self, area: Rect, buf: &mut Buffer, row: usize) {
        let Some((inset, links)) = self.row_links(row) else {
            return;
        };
        for link in links.iter().filter(|link| link.agent_id().is_some()) {
            let columns = (inset + link.columns.start)
                ..(inset + link.columns.end).min(usize::from(area.width));
            if !columns.is_empty() {
                buf.set_style(
                    Rect::new(
                        area.x + columns.start as u16,
                        area.y,
                        columns.len() as u16,
                        1,
                    ),
                    Style::default().underlined(),
                );
            }
        }
    }

    pub(super) fn document_links(&self) -> Vec<(Vec<Range<usize>>, ReaderLink)> {
        // Wrapped table cells can interleave fragments of different links on each row.
        let mut stops: Vec<(Vec<Range<usize>>, ReaderLink)> = Vec::new();
        let mut occurrences = std::collections::HashMap::new();
        for (index, row) in self.rows.iter().enumerate() {
            let inset = row.first_column - row.prefix_columns;
            for link in &row.line.hyperlinks {
                let Some(destination) = link.reader_destination(/*documents*/ true) else {
                    continue;
                };
                let offset = |column: usize| {
                    self.position_at(index, (inset + column).min(usize::from(u16::MAX)) as u16)
                };
                let range = offset(link.columns.start)..offset(link.columns.end);
                if range.is_empty() {
                    continue;
                }
                let index = occurrences
                    .entry(link.source.markdown_offset())
                    .or_insert(stops.len());
                if let Some((ranges, previous_destination)) = stops.get_mut(*index)
                    && *previous_destination == destination
                {
                    // Without a Markdown source offset only touching fragments identify one link.
                    if let Some(previous) = ranges.last_mut()
                        && previous.end == range.start
                    {
                        previous.end = range.end;
                        continue;
                    }
                    if link.source.markdown_offset().is_some() {
                        ranges.push(range);
                        continue;
                    }
                }
                *index = stops.len();
                stops.push((vec![range], destination));
            }
        }
        stops
    }

    /// Resolve an OSC-8 destination or a document target when the workspace enables previews.
    #[cfg(test)]
    pub(super) fn reader_link_at(
        &self,
        row: usize,
        column: u16,
        documents: bool,
    ) -> Option<ReaderLink> {
        self.raw_link_at(row, column)?.reader_destination(documents)
    }

    pub(super) fn raw_link_at(&self, row: usize, column: u16) -> Option<&TerminalHyperlink> {
        let (inset, links) = self.row_links(row)?;
        let column = usize::from(column).checked_sub(inset)?;
        links.iter().find(|link| link.columns.contains(&column))
    }

    pub(super) fn row_links(&self, row: usize) -> Option<(usize, &[TerminalHyperlink])> {
        let row = self.rows.get(row)?;
        Some((
            row.first_column - row.prefix_columns,
            &row.painted_line().hyperlinks,
        ))
    }

    fn visible_rows(&self, area: Rect, start_row: usize) -> impl Iterator<Item = (u16, &TextRow)> {
        let height = if area.width == 0 { 0 } else { area.height };
        debug_assert!(area.width == 0 || area.width == self.width);
        self.rows
            .iter()
            .skip(start_row)
            .take(usize::from(height))
            .enumerate()
            .map(|(row, text)| (row as u16, text))
    }

    fn from_logical(logical: Vec<LogicalLine>, width: u16) -> Self {
        let width = width.max(/*other*/ 1);
        let mut text = String::new();
        let mut rows = Vec::new();
        for (index, line) in logical.iter().enumerate() {
            if index > 0 {
                text.push('\n');
            }
            let start = text.len();
            text.extend(
                line.line
                    .line
                    .spans
                    .iter()
                    .map(|span| span.content.as_ref()),
            );
            rows.extend(layout_line(line, start, width));
            if let Some(row) = rows.last_mut() {
                row.line_end = Some(text.len());
            }
        }
        Self {
            blocks: Default::default(),
            image: None,
            tool_image: None,
            image_left_aligned: false,
            has_markdown_images: false,
            inline_images: Vec::new(),
            embedded_images: Vec::new(),
            dot_source: None,
            dot_frame: None,
            logical,
            text,
            mapping_bytes: rows
                .iter()
                .filter_map(|row| row.visual.as_ref())
                .map(|row| row.offsets.capacity() * size_of::<Range<usize>>())
                .sum(),
            rows,
            width,
            separated: false,
            disclosure: false,
            first_command: None,
            leading_blank_hidden: false,
            disclosure_control: None,
        }
    }
}

fn table_cell_intersection(ranges: &[Range<usize>], within: &Range<usize>) -> Option<Range<usize>> {
    let fragment = ranges.get(ranges.partition_point(|range| range.end < within.start))?;
    let start = within.start.max(fragment.start);
    let end = within.end.min(fragment.end);
    // An empty cell still contributes a row when copying a rectangle.
    (start < end || start == end && fragment.is_empty()).then_some(start..end)
}

fn layout_line(logical: &LogicalLine, text_start: usize, width: u16) -> Vec<TextRow> {
    let content_width = width.saturating_sub(logical.right_reserve).max(/*other*/ 1);
    let mut logical = Cow::Borrowed(logical);
    if line_width(&logical.initial_indent) >= usize::from(content_width)
        || line_width(&logical.subsequent_indent) >= usize::from(content_width)
    {
        let logical = logical.to_mut();
        logical.initial_indent = Line::default();
        logical.subsequent_indent = Line::default();
    }
    let mut line = logical.line.clone();
    line.source = Some(LogicalLineSource::new(
        line.line
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect(),
    ));
    let options = RtOptions::new(usize::from(content_width))
        .initial_indent(logical.initial_indent.clone())
        .subsequent_indent(logical.subsequent_indent.clone());
    let (wrapped, tab_stops) = if line
        .line
        .spans
        .iter()
        .any(|span| span.content.contains('\t'))
    {
        tabs::wrap_line(&logical, usize::from(content_width))
    } else {
        let wrapped = match logical.wrap_policy {
            LineWrapPolicy::Word => word_wrap_line_with_source(&line.line, options),
            LineWrapPolicy::UrlAware => adaptive_wrap_line_to_width(&line.line, options),
            LineWrapPolicy::Hard => hard_wrap_line(&line.line, options),
        };
        let stops = (0..wrapped.len())
            .map(|_| tabs::TabStops::default())
            .collect();
        (wrapped, stops)
    };
    // This source covers the whole logical line, so wrapping already supplies final row offsets.
    let positions = wrapped
        .iter()
        .map(|row| (row.range.clone(), row.prefix_bytes))
        .collect::<Vec<_>>();
    remap_source_wrapped_line(&line, wrapped)
        .into_iter()
        .zip(positions)
        .zip(tab_stops)
        .map(|((mut wrapped, (source, prefix_bytes)), tabs)| {
            wrapped.line.alignment = line.line.alignment;
            for link in &mut wrapped.hyperlinks {
                link.columns = tabs.project_link(link.columns.clone());
            }
            let displayed: String = wrapped
                .line
                .spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect();
            let prefix_columns = display_width(&displayed[..prefix_bytes]);
            let columns = usize::from(content_width);
            let text_width = display_width(&displayed);
            let first_column = match line.line.alignment.unwrap_or(Alignment::Left) {
                Alignment::Left => 0,
                Alignment::Center => (columns / 2).saturating_sub(text_width / 2),
                Alignment::Right => columns.saturating_sub(text_width),
            };
            let range = text_start + source.start..text_start + source.end;
            let start = logical.origin.range.start;
            let visual = bidi::project(
                &wrapped,
                &logical.origin,
                start + source.start..start + source.end,
                columns,
            );
            TextRow {
                markdown_reply: crate::style::ReplyColors::new(
                    &logical.origin,
                    logical.origin.range.start + source.start,
                    prefix_bytes,
                ),
                visual: visual.map(Box::new),
                line: wrapped,
                source: range,
                line_end: None,
                content_width,
                first_column: first_column + prefix_columns,
                prefix_columns,
                marker_only: logical.origin.range.is_empty()
                    && logical
                        .origin
                        .copy
                        .as_ref()
                        .is_some_and(|copy| copy.has_list_marker()),
                tabs,
            }
        })
        .collect()
}

/// Reuse the diff renderer's hard wrapping while preserving its distinct first/continuation gutters.
fn hard_wrap_line(line: &Line<'static>, options: RtOptions<'static>) -> Vec<WrappedLine<'static>> {
    let first_width = options
        .width
        .saturating_sub(options.initial_indent.width())
        .max(/*other*/ 1);
    let first = crate::diff_render::wrap_styled_spans(&line.spans, first_width)
        .into_iter()
        .next()
        .unwrap_or_default();
    let mut offset = first.iter().map(|span| span.content.len()).sum();
    let prefix_bytes = options
        .initial_indent
        .spans
        .iter()
        .map(|span| span.content.len())
        .sum();
    let mut initial = options.initial_indent.clone().style(line.style);
    initial.spans.extend(first);
    let mut out = vec![WrappedLine {
        line: initial,
        range: 0..offset,
        prefix_bytes,
    }];
    let total = line.spans.iter().map(|span| span.content.len()).sum();
    let remainder = logical::slice_line(line, offset..total);
    let continuation_width = options
        .width
        .saturating_sub(options.subsequent_indent.width())
        .max(/*other*/ 1);
    for chunk in crate::diff_render::wrap_styled_spans(&remainder.spans, continuation_width) {
        let length: usize = chunk.iter().map(|span| span.content.len()).sum();
        if length == 0 {
            continue;
        }
        let mut continuation = options.subsequent_indent.clone().style(line.style);
        let prefix_bytes = continuation
            .spans
            .iter()
            .map(|span| span.content.len())
            .sum();
        continuation.spans.extend(chunk);
        out.push(WrappedLine {
            line: continuation,
            range: offset..offset + length,
            prefix_bytes,
        });
        offset += length;
    }
    out
}

#[cfg(test)]
#[path = "text_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "diff_source_tests.rs"]
mod diff_source_tests;

#[cfg(test)]
#[path = "source_cell_tests.rs"]
mod source_cell_tests;

#[cfg(test)]
#[path = "prompt_style_tests.rs"]
mod prompt_style_tests;

#[cfg(test)]
#[path = "text_tabs_tests.rs"]
mod tab_tests;
