#![cfg(test)]
//! Regression coverage for shaded spaces across terminal redraws.

use super::*;
use crate::terminal_palette::indexed_color;
use pretty_assertions::assert_eq;

#[test]
fn shaded_spaces_survive_narrowing_a_shaded_row() {
    let area = Rect::new(
        /*x*/ 0, /*y*/ 0, /*width*/ 40, /*height*/ 1,
    );
    let mut terminal = Terminal::with_options(VT100Backend::new(area.width, area.height)).unwrap();
    terminal.set_viewport_area(area);

    // Restoring the sidebar moves the message up onto its full-width top padding.
    for (width, text) in [(area.width, ""), (28, "Show the two demo files.")] {
        terminal
            .draw(|frame| {
                Paragraph::new(text)
                    .style(Style::default().bg(indexed_color(/*index*/ 238)))
                    .render(Rect { width, ..area }, frame.buffer_mut());
            })
            .unwrap();
    }

    // Erased cells have empty contents in vt100, while printed spaces retain " ".
    let screen = terminal.backend().vt100().screen();
    let shaded = (0..area.width)
        .map(|x| screen.cell(/*row*/ 0, x).unwrap())
        .filter(|cell| cell.bgcolor() == vt100::Color::Idx(238))
        .map(vt100::Cell::contents)
        .collect::<String>();
    assert_snapshot!(format!("[{shaded}]"), @"[Show the two demo files.    ]");
}

#[test]
fn scrolling_a_shaded_heading_over_a_wide_glyph_repaints_the_exposed_space() {
    let bg = indexed_color(/*index*/ 238);
    for width in [14, 40] {
        let area = Rect::new(/*x*/ 0, /*y*/ 0, width, /*height*/ 1);
        let style = Style::default().bg(bg);
        let old = styled_row(area, "  • 保存预约记录", style);
        let mut new = styled_row(area, "  ## 预约流程", style);
        // 程 covers the first half of 记. Its other half compares equal to a shaded space.
        assert_eq!(old[(13, 0)], new[(13, 0)]);
        let gap_writes = |buf: &Buffer| {
            diff_buffers(&old, buf)
                .into_iter()
                .filter_map(|cmd| match cmd {
                    DrawCommand::Put { x: 13, y: 0, cell } => Some(cell),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(gap_writes(&new), vec![new[(13, 0)].clone()]);
        assert!(diff_buffers(&new, &new).is_empty());
        new[(13, 0)].set_diff_option(CellDiffOption::Skip);
        assert!(gap_writes(&new).is_empty());
    }
}

#[test]
fn wide_overlap_repaints_each_exposed_styled_space() {
    let shaded = Style::default().bg(indexed_color(/*index*/ 238));
    let reversed = Style::default().bold().reversed();
    // 界ﾞ occupies three columns, including the halfwidth sound mark.
    for (old, new, style, exposed) in [
        (" 界ﾞ", "文", shaded, 2..4),
        ("  界", "文ﾞ", shaded, 3..4),
        (" 界", "文", reversed, 2..3),
    ] {
        let area = Rect::new(/*x*/ 5, /*y*/ 2, exposed.end, /*height*/ 1);
        let old = styled_row(area, old, style);
        let new = styled_row(area, new, style);
        let writes = diff_buffers(&old, &new);
        for offset in exposed {
            let pos = (area.x + offset, area.y);
            assert_eq!(old[pos], new[pos]);
            assert!(writes.iter().any(|cmd| matches!(
                cmd, DrawCommand::Put { x, y, cell } if (*x, *y) == pos && *cell == new[pos]
            )));
        }
    }
}

#[test]
fn wide_overlap_does_not_repaint_inside_the_next_glyph() {
    let area = Rect::new(
        /*x*/ 0, /*y*/ 0, /*width*/ 4, /*height*/ 1,
    );
    let style = Style::default().reversed();
    let old = styled_row(area, " 界ﾞ", style);
    let new = styled_row(area, "文中", style);
    assert!(
        !diff_buffers(&old, &new)
            .iter()
            .any(|cmd| matches!(cmd, DrawCommand::Put { x: 3, .. }))
    );
}

fn styled_row(area: Rect, text: &str, style: Style) -> Buffer {
    let mut buf = Buffer::empty(area);
    Paragraph::new(text).style(style).render(area, &mut buf);
    buf
}
