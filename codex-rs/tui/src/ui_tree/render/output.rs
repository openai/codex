//! Owned, viewport-relative line boxes. Painting has no access to a prepared
//! node or any line breaker. Resolve colors and hyperlink policy at paint time.

use super::Fragment;
use super::Paint;
use super::RenderTheme;
use crate::terminal_hyperlinks::mark_hyperlink_cells;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::layout::Size;
use ratatui::style::Style;
use syntect::highlighting::Theme;

#[derive(Debug, Default)]
pub(in crate::ui_tree) struct LayoutTree {
    pub(super) size: Size,
    lines: Vec<LineBox>,
}

#[derive(Debug, Default)]
struct LineBox {
    runs: Vec<PositionedRun>,
    // The viewport marker is independent of paragraph-local line clamps.
    overflow: Option<(u16, Paint)>,
}

#[derive(Debug)]
struct PositionedRun {
    x: u16,
    cells: u16,
    content: Content,
    paint: Paint,
}

#[derive(Debug)]
enum Content {
    Text(String),
    // Padding and horizontal rules occupy an interval, regardless of its size.
    Fill(&'static str),
}

impl LayoutTree {
    fn line(&mut self, y: usize) -> &mut LineBox {
        if self.lines.len() <= y {
            self.lines.resize_with(y + 1, LineBox::default);
        }
        &mut self.lines[y]
    }

    pub(super) fn push(
        &mut self,
        y: usize,
        x: usize,
        text: &str,
        cells: usize,
        paint: &Paint,
        source: Fragment<'_>,
    ) {
        let fill = match source {
            Fragment::Padding(..) | Fragment::Gap(..) | Fragment::Background(..) => Some(" "),
            _ => None,
        };
        let line = self.line(y);
        if let Some(previous) = line.runs.last_mut()
            && usize::from(previous.x) + usize::from(previous.cells) == x
            && previous.paint == *paint
        {
            let merged = match (&mut previous.content, fill) {
                (Content::Fill(old), Some(glyph)) => *old == glyph,
                // Joining at an ASCII seam cannot form a new grapheme, so the
                // measured advances stay valid even across independently laid out runs.
                (Content::Text(old), None)
                    if old.as_bytes().last().is_some_and(u8::is_ascii)
                        && text.as_bytes().first().is_some_and(u8::is_ascii) =>
                {
                    old.push_str(text);
                    true
                }
                _ => false,
            };
            if merged {
                previous.cells += cells as u16;
                return;
            }
        }
        line.runs.push(PositionedRun {
            x: x as u16,
            cells: cells as u16,
            content: match fill {
                Some(glyph) => Content::Fill(glyph),
                None => Content::Text(text.to_owned()),
            },
            paint: paint.clone(),
        });
    }

    pub(super) fn overflow(&mut self, y: usize, x: usize, paint: Paint) {
        self.line(y).overflow = Some((x as u16, paint));
    }

    pub(in crate::ui_tree) fn paint(
        &self,
        area: Rect,
        theme: &Theme,
        buf: &mut Buffer,
        plain_style: Option<Style>,
    ) {
        let area = area.intersection(buf.area);
        let mut theme = RenderTheme::new(theme);
        for (line, row) in self.lines.iter().zip(area.rows()) {
            for run in &line.runs {
                if run.x >= row.width {
                    continue;
                }
                let cells = run.cells.min(row.width - run.x);
                let x = row.x + run.x;
                let style = plain_style.unwrap_or_else(|| run.paint.style(&mut theme));
                match &run.content {
                    Content::Text(text) => {
                        buf.set_stringn(x, row.y, text, usize::from(cells), style);
                    }
                    Content::Fill(glyph) => {
                        for column in x..x + cells {
                            buf[(column, row.y)].set_symbol(glyph).set_style(style);
                        }
                    }
                }
                if plain_style.is_none()
                    && let Some(href) = &run.paint.href
                {
                    mark_hyperlink_cells(buf, Rect::new(x, row.y, cells, 1), href);
                }
            }
            if let Some((offset, paint)) = &line.overflow
                && *offset < row.width
            {
                let style = plain_style.unwrap_or_else(|| paint.style(&mut theme));
                buf.set_string(row.x + offset, row.y, "…", style);
            }
        }
    }
}

#[cfg(test)]
#[path = "output_tests.rs"]
mod tests;
