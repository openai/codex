//! Visual order for message prose and RTL grids on terminals without bidi layout. Resolve direction on
//! the logical paragraph, then permute graphemes only after wrapping. The terminal
//! still supplies glyph shaping. Never use the visual line as a copy or reflow source.

use super::HyperlinkLine;
use super::LogicalLineSource;
use super::line_text;
use super::push_link_range;
use super::push_styled_content;
use crate::text_formatting::contains_rtl_or_arabic_number;
use crate::width::display_width;
use icu_properties::CodePointMapData;
use icu_properties::props::BidiMirroringGlyph;
use ratatui::text::Line;
use std::borrow::Cow;
use std::ops::Range;
use std::sync::Arc;
use unicode_bidi::BidiClass;
use unicode_bidi::Level;
use unicode_bidi::ParagraphBidiInfo;
use unicode_bidi::bidi_class;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthChar;

pub(crate) fn prepare_message(lines: &mut [HyperlinkLine]) {
    for source in lines.iter_mut().filter_map(|line| line.source.as_mut()) {
        source.message = true;
    }
}

pub(crate) fn session_lines(mut lines: Vec<HyperlinkLine>, enabled: bool) -> Vec<HyperlinkLine> {
    if enabled {
        resolve_paragraphs(&mut lines);
    }
    lines
}

pub(crate) fn resolve_paragraphs(lines: &mut [HyperlinkLine]) {
    'paragraph: for group in lines.chunk_by_mut(|a, b| {
        matches!(
            (&a.source, &b.source),
            (Some(a), Some(b)) if Arc::ptr_eq(&a.text, &b.text)
        )
    }) {
        let Some(source) = &group[0].source else {
            continue;
        };
        if source.message
            && let Some(table) = source.copy.as_ref().and_then(|copy| copy.table.as_ref())
            && table.rtl_width.is_some()
        {
            // Level 1 reverses the grid. Nest each cell two levels deeper so its
            // own paragraph keeps its reading order, independent of adjacent cells.
            let mut levels = vec![Level::rtl(); source.text.len()];
            for (output, cell) in table.source_fragments() {
                // Wrapping can trim a whitespace-only cell out of the displayed row.
                let Some(slot) = levels.get_mut(output.clone()) else {
                    continue;
                };
                if let Some(cell_levels) = &cell.bidi {
                    slot.copy_from_slice(&cell_levels[cell.range.clone()]);
                } else {
                    slot.fill(Level::ltr());
                }
                for level in slot {
                    if level.raise(/*amount*/ 2).is_err() {
                        continue 'paragraph;
                    }
                }
            }
            let levels: Arc<[Level]> = levels.into();
            for source in group.iter_mut().filter_map(|line| line.source.as_mut()) {
                source.bidi = Some(Arc::clone(&levels));
            }
            continue;
        }
        // Invisible direction changes can disguise executable syntax. Allow zero-width
        // nonspacing marks and boundary neutrals (e.g. joiners), which set no direction.
        if !source.message || source
            .copy
            .as_ref()
            .is_some_and(|copy| copy.code || copy.table.is_some() || copy.code_source.is_some())
            // Do not move text across shell operators or substitution markers.
            || source.text.contains(['\t', ';', '|', '<', '>', '$', '`'])
            || !contains_rtl_or_arabic_number(&source.text)
            || source.text.chars().any(|c| {
                c.width() == Some(0) && !matches!(bidi_class(c), BidiClass::NSM | BidiClass::BN)
            })
        {
            continue;
        }
        // Treat URLs and literals as strong LTR tokens without changing byte offsets.
        let mut text = Cow::Borrowed(source.text.as_ref());
        for (range, _) in super::web_link_ranges(&source.text) {
            text.to_mut()
                .replace_range(range.clone(), &"a".repeat(range.len()));
        }
        // Keep the generated Markdown heading marker on the left.
        let heading = source
            .copy
            .as_ref()
            .filter(|_| source.labelled_body.is_none())
            .map_or(0, |copy| copy.heading);
        let Some(body) = text.get(heading..) else {
            continue;
        };
        let check_colors = body.contains('#');
        if body.contains('&') || (check_colors && source.labelled_body.is_some()) {
            continue;
        }
        // Moving a shell comment across a command can change what runs on
        // paste. Only allow complete inline colors between runs of RTL prose.
        if check_colors
            && body.split_whitespace().any(|word| {
                // A leading mark travels with the space separating two words.
                word.starts_with(|c| bidi_class(c) == BidiClass::NSM)
                    || !word
                        .chars()
                        .any(|c| c.is_alphanumeric() && bidi_class(c) != BidiClass::NSM)
            })
        {
            continue;
        }
        let rtl_prose = |part: &str| {
            part.chars()
                .any(|c| c.is_alphabetic() && matches!(bidi_class(c), BidiClass::R | BidiClass::AL))
                && part.chars().all(|c| {
                    matches!(
                        bidi_class(c),
                        BidiClass::R
                            | BidiClass::AL
                            | BidiClass::NSM
                            | BidiClass::EN
                            | BidiClass::AN
                    ) || c == ' '
                        || matches!(c, '«' | '»' | '“' | '”' | '.' | ',' | ':' | '،' | '؟')
                })
        };
        let mut prose_start = heading;
        for range in source.copy.iter().flat_map(|copy| &copy.literal_ranges) {
            let mut range = range.clone();
            if check_colors {
                let Some(hex) = text.get(range.clone()).and_then(|s| s.strip_prefix('#')) else {
                    continue 'paragraph;
                };
                // Keep attached punctuation with the color so a trailing period
                // cannot turn a shell comment into a ".#abc" argument.
                let rest = text[range.end..].trim_start_matches(['.', ',', ':', '،', '؟']);
                if !matches!(hex.len(), 3 | 4 | 6 | 8)
                    || !hex.bytes().all(|b| b.is_ascii_hexdigit())
                    || !text
                        .get(prose_start..range.start)
                        .is_some_and(|part| part.ends_with(' ') && rtl_prose(part))
                    || !rest.starts_with(' ')
                {
                    continue 'paragraph;
                }
                range.end = text.len() - rest.len();
                prose_start = range.end;
            }
            if text.get(range.clone()).is_some() {
                text.to_mut()
                    .replace_range(range.clone(), &"a".repeat(range.len()));
            }
        }
        if check_colors && !text.get(prose_start..).is_some_and(rtl_prose) {
            continue;
        }
        // An unquoted URL's & is also a shell operator. An LTR base keeps the
        // masked URL at level zero, so no text can move across that boundary.
        let base = source.text.contains('&').then_some(Level::ltr());
        let mut levels = ParagraphBidiInfo::new(&text, base).levels;
        levels[..heading].fill(Level::ltr());
        let levels: Arc<[Level]> = levels.into();
        for source in group.iter_mut().filter_map(|line| line.source.as_mut()) {
            source.bidi = Some(Arc::clone(&levels));
        }
    }
}

/// A projected row and the logical body bytes under each of its visible body cells.
pub(crate) struct VisualRow {
    pub(crate) line: HyperlinkLine,
    pub(crate) offsets: Vec<Range<usize>>,
}

pub(crate) fn row_levels(line: &HyperlinkLine) -> Option<&[Level]> {
    let source = line.source.as_ref()?;
    source.bidi.as_ref()?.get(source.range.clone())
}

pub(crate) fn paint_rows(lines: &mut [HyperlinkLine], width: usize) {
    resolve_paragraphs(lines);
    for line in lines {
        if let Some(source) = &line.source
            && let Some(visual) = project(line, source, source.range.clone(), width)
        {
            *line = visual.line;
        }
    }
}

pub(crate) fn project(
    line: &HyperlinkLine,
    origin: &LogicalLineSource,
    range: Range<usize>,
    width: usize,
) -> Option<VisualRow> {
    let levels = origin.bidi.as_ref()?.get(range.clone())?;
    let source = line.source.as_ref()?;
    // Never reorder across terminal autowrap boundaries (e.g. an oversized URL).
    if line.width() > width || levels.len() != source.range.len() {
        return None;
    }
    let text = line_text(&line.line);
    let start = source.prefix_bytes;
    let body = text.get(start..start + levels.len())?;
    if Some(body) != source.text.get(source.range.clone()) {
        return None;
    }
    // Only whole words passed the paragraph checks. A hard wrap can expose
    // a fragment such as "." or "cd" as a separate shell word on either row.
    let check_colors = origin
        .copy
        .as_ref()
        .and_then(|copy| copy.literal_ranges.first())
        .is_some_and(|literal| origin.text.as_bytes().get(literal.start) == Some(&b'#'));
    if check_colors
        && [range.start, range.end].into_iter().any(|at| {
            at > 0 && at < origin.text.len() && !origin.text.as_bytes()[at - 1..=at].contains(&b' ')
        })
    {
        return None;
    }
    // Keep synthetic gutters and trailing wrap padding outside the bidi run.
    let end = start + body.trim_end().len();
    let mut spans = line.line.spans.iter();
    let mut span = spans.next()?;
    let mut span_end = span.content.len();
    let mut column = 0;
    let mut links = line.hyperlinks.iter().peekable();
    let mut graphemes = Vec::new();
    let mut row_levels = Vec::new();
    for (byte, grapheme) in text.grapheme_indices(/*is_extended*/ true) {
        while byte >= span_end {
            span = spans.next()?;
            span_end += span.content.len();
        }
        let level = if (start..end).contains(&byte) {
            levels[byte - start]
        } else {
            Level::ltr()
        };
        row_levels.push(level);
        let cells = display_width(grapheme);
        while links.peek().is_some_and(|link| link.columns.end <= column) {
            links.next();
        }
        let link = links
            .peek()
            .copied()
            .filter(|link| link.columns.contains(&column));
        graphemes.push((byte, grapheme, cells, span.style, link));
        column += cells;
    }
    let mut visual = HyperlinkLine::new(Line::default().style(line.line.style));
    visual.line.alignment = line.line.alignment;
    let mut offsets = Vec::new();
    // The renderer omits trailing grid padding. On the visual left it is
    // needed for alignment, but must not introduce copyable source bytes.
    let mut padding = origin
        .copy
        .as_ref()
        .and_then(|copy| copy.table.as_ref()?.rtl_width)
        .filter(|_| range == (0..origin.text.len()))
        .map_or(0, |grid| {
            grid.saturating_sub(super::source_text_width(body))
                .min(width - line.width())
        });
    let mut first_body_cell = check_colors;
    column = 0;
    for index in ParagraphBidiInfo::reorder_visual(&row_levels) {
        let (byte, grapheme, cells, style, link) = graphemes[index];
        if cells == 0 {
            continue;
        }
        if padding > 0 && (start..end).contains(&byte) {
            push_styled_content(
                &mut visual.line.spans,
                &" ".repeat(padding),
                line.line.style,
            );
            offsets.resize(padding, body.len()..body.len());
            column += padding;
            padding = 0;
        }
        // Wrapping can leave a color at either edge. Preserve whether the
        // physical row starts with a comment in terminal scrollback.
        if first_body_cell && (start..end).contains(&byte) && !grapheme.trim().is_empty() {
            if grapheme.starts_with('#') != body.trim_start().starts_with('#') {
                return None;
            }
            first_body_cell = false;
        }
        let mut symbol = Cow::Borrowed(grapheme);
        if row_levels[index].is_rtl()
            && let Some(base) = grapheme.chars().next()
            && let Some(mirror) = CodePointMapData::<BidiMirroringGlyph>::new()
                .get(base)
                .mirroring_glyph
        {
            symbol
                .to_mut()
                .replace_range(..base.len_utf8(), mirror.encode_utf8(&mut [0; 4]));
        }
        push_styled_content(&mut visual.line.spans, &symbol, style);
        if let Some(link) = link {
            push_link_range(&mut visual, column..column + cells, link);
        }
        if (start..start + body.len()).contains(&byte) {
            let offset = byte - start;
            offsets.resize(offsets.len() + cells, offset..offset + grapheme.len());
        }
        column += cells;
    }
    Some(VisualRow {
        line: visual,
        offsets,
    })
}
