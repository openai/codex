//! Check retained geometry, independent repaint, and bounded layout work.

use super::Content;
use crate::ui_tree::UiTree;
use crate::ui_tree::counted_layout;
use pretty_assertions::assert_eq;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::layout::Size;
use ratatui::style::Style;
use syntect::highlighting::Theme;

#[test]
fn retained_text_scales_with_visible_styled_spans() {
    let line = "x".repeat(120);
    let tree = serde_json::to_string(&format!("{line}\n{line}\n{line}\n{line}"))
        .unwrap()
        .parse::<UiTree>()
        .unwrap()
        .prepare();
    let layout = tree.layout(Size::new(120, 4));
    assert_eq!(layout.lines.len(), 4);
    for line in layout.lines {
        assert_eq!(line.runs.len(), 1);
        assert!(matches!(&line.runs[0].content, Content::Text(s) if s == &"x".repeat(120)));
    }

    let tree = r#"{"type":"text","children":["one two ",{"type":"bold","children":["three"]}]}"#
        .parse::<UiTree>()
        .unwrap()
        .prepare();
    let layout = tree.layout(Size::new(30, 1));
    assert_eq!(layout.lines[0].runs.len(), 2);
    assert!(matches!(&layout.lines[0].runs[0].content, Content::Text(s) if s == "one two "));
}

// Check the retained geometry before paint clips it to the buffer. Otherwise
// an oversized run can be invisible both in snapshots and in painted cells.
impl super::LayoutTree {
    pub(in crate::ui_tree::render) fn check_geometry(&self, bounds: Size) {
        assert!(self.size.width <= bounds.width && self.size.height <= bounds.height);
        assert!(self.lines.len() <= usize::from(self.size.height));
        for (y, line) in self.lines.iter().enumerate() {
            let mut end = 0;
            for run in &line.runs {
                assert!(run.x >= end, "overlapping retained runs at row {y}");
                end = run.x.checked_add(run.cells).expect("run end overflow");
                assert!(end <= self.size.width, "run outside measured row {y}");
            }
            if let Some((x, _)) = line.overflow {
                assert!(
                    end <= x && x < self.size.width,
                    "invalid overflow at row {y}"
                );
            }
        }
    }
}

#[test]
fn repeated_short_paint_preserves_the_taller_measurement() {
    let tree = r#""one\ntwo\nthree""#.parse::<UiTree>().unwrap().prepare();
    let bounds = Size::new(10, 3);
    let area = Rect::new(0, 0, 10, 2);
    let theme = Theme::default();
    let frame = || {
        let size = tree.measure(bounds);
        let mut cells = Buffer::empty(area);
        tree.render(area, &theme, &mut cells, /*plain_style*/ None);
        (size, cells)
    };
    let (first, cold) = counted_layout(frame);
    assert!(cold > 0);
    assert_eq!(first.0.height, 3);
    let mut fresh = Buffer::empty(area);
    tree.layout(area.as_size())
        .paint(area, &theme, &mut fresh, /*plain_style*/ None);
    assert_eq!(first.1, fresh);
    let (second, visits) = counted_layout(frame);
    assert_eq!(second, first);
    assert_eq!(visits, 0, "identical frame repeated layout");
}

#[test]
fn plain_repaint_clears_links_and_paints_fills_at_a_new_origin() {
    let tree = r#"{"type":"row","props":{"gap":2,"background":"surface"},"children":[
        {"type":"link","props":{"href":"https://example.com"},"children":["A"]},
        {"type":"text","children":["B"]}
    ]}"#
    .parse::<UiTree>()
    .unwrap()
    .prepare();
    let theme = Theme::default();
    let original = Rect::new(0, 0, 4, 1);
    let mut linked = Buffer::empty(original);
    tree.render(original, &theme, &mut linked, /*plain_style*/ None);
    assert!(crate::custom_terminal::osc8_hyperlink_parts(linked[(0, 0)].symbol()).is_some());

    let area = Rect::new(2, 1, 4, 1);
    let mut actual = Buffer::empty(Rect::new(0, 0, 8, 3));
    for cell in &mut actual.content {
        cell.set_symbol("#").set_style(Style::default().bold());
    }
    let mut expected = actual.clone();
    let plain = Style::reset().dim();
    expected.set_string(area.x, area.y, "A  B", plain);
    let (_, visits) = counted_layout(|| tree.render(area, &theme, &mut actual, Some(plain)));
    assert_eq!(visits, 0);
    assert_eq!(actual, expected);

    let mut restored = Buffer::empty(original);
    let (_, visits) = counted_layout(|| {
        tree.render(original, &theme, &mut restored, /*plain_style*/ None);
    });
    assert_eq!(visits, 0);
    assert_eq!(restored, linked);
}

#[test]
#[should_panic(expected = "run outside measured row")]
fn rejects_an_oversized_run_even_when_paint_hides_it() {
    let tree = r#""abcd""#.parse::<UiTree>().unwrap().prepare();
    let area = Rect::new(0, 0, 4, 1);
    let theme = Theme::default();
    let mut retained = tree.layout(area.as_size());
    let mut before = Buffer::empty(area);
    let mut after = Buffer::empty(area);
    retained.paint(area, &theme, &mut before, /*plain_style*/ None);
    retained.lines[0].runs[0].cells += 1;
    retained.paint(area, &theme, &mut after, /*plain_style*/ None);
    assert_eq!(before, after);
    retained.check_geometry(area.as_size());
}
