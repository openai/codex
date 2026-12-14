//! Resolve informative foregrounds against their actual background before palette reduction.

use crate::color::blend;
use crate::color::is_light;
use crate::color::perceptual_distance;
use crate::markdown_copy::CopyLine;
use crate::terminal_hyperlinks::HyperlinkLine;
use crate::terminal_hyperlinks::LogicalLineSource;
use crate::terminal_hyperlinks::bidi::VisualRow;
use crate::terminal_palette::StdoutColorLevel;
use crate::terminal_palette::XTERM_COLORS;
use crate::terminal_palette::best_color_for_level;
use crate::terminal_palette::indexed_color;
use crate::terminal_palette::rgb_color;
use ratatui::style::Color;
use ratatui::style::Modifier;
use ratatui::style::Style;
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

const MIN_TEXT_CONTRAST: f64 = 4.5;
const MAX_CACHED_FOREGROUNDS: usize = 512;

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
struct ForegroundKey {
    preferred: (u8, u8, u8),
    background: Option<(u8, u8, u8)>,
    level: StdoutColorLevel,
    contrast: Contrast,
}

thread_local! {
    // Diff spans reuse a small palette. Bound storage even when themes contain many colors.
    // Resolved backgrounds and capabilities are part of the key, so probe/theme changes cannot
    // reuse a result for the previous surface.
    static FOREGROUNDS: RefCell<HashMap<ForegroundKey, Color>> = RefCell::default();
}

pub(super) fn selection_style(background: Option<(u8, u8, u8)>, level: StdoutColorLevel) -> Style {
    let fallback = Style::default()
        .fg(Color::Reset)
        .bg(Color::Reset)
        .bold()
        .not_dim()
        .reversed();
    let Some(background) = background else {
        return fallback;
    };
    let (preferred, alternate) = if is_light(background) {
        (super::CHATGPT_BLUE_100, super::CHATGPT_BLUE_200)
    } else {
        (super::CHATGPT_BLUE_200, super::CHATGPT_BLUE_100)
    };
    let mut fill = best_color_for_level(preferred, level);
    let resolve = |color| match color {
        Color::Rgb(r, g, b) => Some((r, g, b)),
        Color::Indexed(index) if index >= 16 => Some(XTERM_COLORS[usize::from(index)]),
        _ => None,
    };
    let Some(mut fill_rgb) = resolve(fill) else {
        return fallback;
    };
    // A subtle fill is intentional, but it must not disappear into a similarly blue canvas.
    if ratio(fill_rgb, background) < 1.25 {
        let alternate_fill = best_color_for_level(alternate, level);
        let alternate_rgb = resolve(alternate_fill).unwrap_or(alternate);
        if ratio(alternate_rgb, background) > ratio(fill_rgb, background) {
            fill = alternate_fill;
            fill_rgb = alternate_rgb;
        }
    }
    Style::default()
        .fg(foreground(
            /*preferred*/ (0, 0, 46),
            Some(fill_rgb),
            level,
        ))
        .bg(fill)
        .bold()
        .not_dim()
        .not_reversed()
}

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
enum Contrast {
    Readable { prose: Option<(u8, u8, u8)> },
    Preserve { prose: Option<(u8, u8, u8)> },
}

/// Shared Markdown ranges and the source position of one wrapped reply row.
pub(crate) struct ReplyColors {
    copy: Option<Arc<CopyLine>>,
    used_modifiers: Modifier,
    start: usize,
    prefix: usize,
}

impl ReplyColors {
    pub(crate) fn new(source: &LogicalLineSource, start: usize, prefix: usize) -> Option<Self> {
        source.markdown_reply.then(|| Self {
            copy: source.copy.clone(),
            used_modifiers: source.span_modifiers
                | source.line_style.add_modifier
                | source.span_style.add_modifier,
            start,
            prefix,
        })
    }

    pub(crate) fn enabled() -> bool {
        crate::terminal_palette::effective_stdout_color_level() == StdoutColorLevel::Ansi256
    }

    pub(crate) fn paint(row: &mut HyperlinkLine, scrollback: bool) {
        if let Some(source) = &row.source
            && let Some(colors) = Self::new(source, source.range.start, source.prefix_bytes)
            && Self::enabled()
        {
            // The native writer applies the row foreground last. Carry it onto
            // inherited spans before clearing it, including rows that skipped wrapping.
            if scrollback && let Some(fg) = row.line.style.fg {
                for span in &mut row.line.spans {
                    if matches!(span.style.fg, Some(Color::Rgb(..))) {
                        continue;
                    }
                    // Only expose a previously hidden table color if we can
                    // verify it is readable on the terminal background.
                    if matches!(fg, Color::Rgb(..))
                        && let Some(rgb) = span.style.fg.and_then(super::explicit_rgb)
                        && let Some(bg) = super::background_rgb(span.style.bg.or(row.line.style.bg))
                        && ratio(rgb, bg) >= MIN_TEXT_CONTRAST
                    {
                        continue;
                    }
                    span.style.fg = Some(fg);
                }
            }
            colors.apply(&mut row.line, /*visual*/ None, /*source*/ "");
            if scrollback {
                row.line.style.fg = None;
            }
        }
    }

    pub(crate) fn apply(
        &self,
        line: &mut ratatui::text::Line<'_>,
        visual: Option<&VisualRow>,
        source: &str,
    ) {
        let default = crate::terminal_palette::default_fg();
        let original = line.style.fg;
        line.style.fg = original
            .map(|fg| Self::foreground(fg, line.style.bg, Contrast::Preserve { prose: default }));
        let inherited = line.style.fg.filter(|fg| *fg != Color::Reset);
        let prose = inherited.map_or(default, super::explicit_rgb);
        // A table header or compact label may change color even when its code
        // already uses an explicit palette entry.
        let table = self.copy.as_ref().and_then(|copy| copy.table.as_ref());
        let check_indexed = matches!(original, Some(Color::Rgb(..)))
            || table.is_some_and(|table| table.record_row.is_some());
        // Defer cues until all the prose colors on this row have been converted.
        let mut literals = Vec::new();
        let mut span_colors = [false; 256];
        let mut unknown_prose = prose.is_none();
        let mut offset = 0usize;
        let mut column = 0usize;
        for span in &mut line.spans {
            let byte = offset.checked_sub(self.prefix);
            let position = if let Some(visual) = visual {
                // A visual span may contain both the gutter and body text.
                let skip = self.prefix.saturating_sub(offset);
                let position = visual.offsets.get(column).map(|range| range.start);
                if let Some(body) = span.content.get(skip..) {
                    column += crate::terminal_hyperlinks::source_text_width(body);
                }
                position
            } else {
                byte
            };
            // The transcript expands each tab to its own span of spaces.
            offset += if byte.and_then(|i| source.as_bytes().get(i)) == Some(&b'\t') {
                1
            } else {
                span.content.len()
            };
            let literal = (check_indexed || matches!(span.style.fg, Some(Color::Rgb(..))))
                && self
                    .copy
                    .as_ref()
                    .zip(position)
                    .is_some_and(|(copy, byte)| code_style_at(copy, self.start + byte));
            if let Some(fg @ Color::Rgb(..)) = span.style.fg {
                // Layout can copy the row foreground onto its prose spans.
                if !literal && original == Some(fg) {
                    span.style.fg = line.style.fg;
                    continue;
                }
                // Keep literals readable even when their theme color matches the background.
                // Native scrollback also needs this check when replacing an inherited color.
                let contrast = if literal || inherited.is_some() {
                    Contrast::Readable { prose }
                } else {
                    Contrast::Preserve { prose }
                };
                let color = Self::foreground(fg, span.style.bg.or(line.style.bg), contrast);
                // Keep a quote's foreground when the terminal canvas is unknown.
                span.style.fg = Some(if color == Color::Reset {
                    inherited.unwrap_or(color)
                } else {
                    color
                });
            }
            if literal && let Some(color) = span.style.fg {
                literals.push((&mut span.style, color));
                continue;
            }
            match span.style.fg {
                Some(Color::Indexed(index @ 16..)) => span_colors[usize::from(index)] = true,
                Some(Color::Rgb(..) | Color::Reset) | None => {}
                // Named colors and the first 16 slots belong to the terminal.
                Some(_) => unknown_prose = true,
            }
        }
        if literals.is_empty() {
            return;
        }
        // Keep bare reverse video for Find and selection. A fixed color pair
        // can match the terminal or theme exactly.
        let cue = [Modifier::BOLD, Modifier::UNDERLINED, Modifier::ITALIC]
            .into_iter()
            .find(|m| !self.used_modifiers.contains(*m))
            .unwrap_or(Modifier::REVERSED | Modifier::UNDERLINED);
        // A wrapped row may omit the styled prose that distinguishes the literal.
        let wrapped = self.start != 0
            || self.copy.as_ref().is_some_and(|copy| {
                // Table rows start at zero, but their cells retain the original ranges.
                copy.byte_len() > offset.saturating_sub(self.prefix)
                    || table.is_some_and(|table| {
                        table.has_separate_label()
                            || table
                                .source_fragments()
                                .any(|(_, cell)| cell.range.len() < cell.text.len())
                    })
            });
        for (style, color) in literals {
            let matches_span =
                matches!(color, Color::Indexed(index) if span_colors[usize::from(index)]);
            if wrapped
                || color == Color::Reset
                || unknown_prose
                || matches_span
                || super::explicit_rgb(color) == prose
            {
                *style = style.add_modifier(cue);
            }
        }
    }

    fn foreground(color: Color, bg: Option<Color>, contrast: Contrast) -> Color {
        let Color::Rgb(r, g, b) = color else {
            return color;
        };
        let background = super::background_rgb(bg);
        if background.is_none() {
            return Color::Reset;
        }
        resolve((r, g, b), background, StdoutColorLevel::Ansi256, contrast)
    }
}

fn code_style_at(copy: &CopyLine, byte: usize) -> bool {
    if let Some(table) = &copy.table {
        return table.source_fragments().any(|(range, cell)| {
            range.contains(&byte)
                && cell.copy.as_ref().is_some_and(|cell_copy| {
                    code_style_at(cell_copy, cell.range.start + byte - range.start)
                })
        });
    }
    [&copy.literal_ranges, &copy.formatted_paths]
        .into_iter()
        .any(|ranges| {
            let index = ranges.partition_point(|range| range.end <= byte);
            ranges.get(index).is_some_and(|range| range.contains(&byte))
        })
}

pub(super) fn foreground(
    preferred: (u8, u8, u8),
    background: Option<(u8, u8, u8)>,
    level: StdoutColorLevel,
) -> Color {
    resolve(
        preferred,
        background,
        level,
        Contrast::Readable { prose: None },
    )
}

fn resolve(
    preferred: (u8, u8, u8),
    background: Option<(u8, u8, u8)>,
    level: StdoutColorLevel,
    contrast: Contrast,
) -> Color {
    FOREGROUNDS.with(|cache| {
        let key = ForegroundKey {
            preferred,
            background,
            level,
            contrast,
        };
        let mut cache = cache.borrow_mut();
        if let Some(color) = cache.get(&key) {
            return *color;
        }
        // Preserve subtle differences between theme colors up to the text contrast target.
        let (minimum, prose) = match (contrast, background) {
            (Contrast::Preserve { prose }, Some(bg)) => (
                ratio(preferred, bg).min(MIN_TEXT_CONTRAST),
                prose.filter(|fg| *fg != preferred),
            ),
            (Contrast::Readable { prose }, _) => (MIN_TEXT_CONTRAST, prose),
            (_, None) => (MIN_TEXT_CONTRAST, None),
        };
        let color = match (background, level) {
            (None, _) => best_color_for_level(preferred, level),
            (Some(background), StdoutColorLevel::TrueColor) => {
                if ratio(preferred, background) >= MIN_TEXT_CONTRAST {
                    rgb_color(preferred)
                } else {
                    let black = (0, 0, 0);
                    let white = (255, 255, 255);
                    let endpoint = if ratio(black, background) >= ratio(white, background) {
                        black
                    } else {
                        white
                    };
                    // Bounded search preserves as much of the requested hue as the surface allows.
                    (1..=255)
                        .map(|step| blend(endpoint, preferred, step as f32 / 255.0))
                        .find(|candidate| ratio(*candidate, background) >= MIN_TEXT_CONTRAST)
                        .map_or_else(|| rgb_color(endpoint), rgb_color)
                }
            }
            (Some(background), StdoutColorLevel::Ansi256) => XTERM_COLORS
                .iter()
                .enumerate()
                .skip(/*n*/ 16)
                .filter(|(_, color)| ratio(**color, background) >= minimum)
                .min_by(|(_, a), (_, b)| {
                    // The prose color may be the only readable palette entry.
                    (Some(**a) == prose)
                        .cmp(&(Some(**b) == prose))
                        .then_with(|| {
                            perceptual_distance(**a, preferred)
                                .total_cmp(&perceptual_distance(**b, preferred))
                        })
                })
                .map_or(Color::Reset, |(index, _)| indexed_color(index as u8)),
            (Some(_), StdoutColorLevel::Ansi16 | StdoutColorLevel::Unknown) => Color::Reset,
        };
        if cache.len() >= MAX_CACHED_FOREGROUNDS {
            cache.clear();
        }
        cache.insert(key, color);
        color
    })
}

fn ratio(a: (u8, u8, u8), b: (u8, u8, u8)) -> f64 {
    let a = luminance(a);
    let b = luminance(b);
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

fn luminance(rgb: (u8, u8, u8)) -> f64 {
    let [r, g, b] = [rgb.0, rgb.1, rgb.2].map(|channel| {
        let value = f64::from(channel) / 255.0;
        if value <= 0.04045 {
            value / 12.92
        } else {
            ((value + 0.055) / 1.055).powf(/*n*/ 2.4)
        }
    });
    0.2126 * r + 0.7152 * g + 0.0722 * b
}

#[cfg(test)]
#[path = "contrast_tests.rs"]
mod tests;
