#![cfg(test)]
//! Compare fixture snapshots of rendered UI Tree text and styling.

use super::UiTree;
use crate::custom_terminal::osc8_hyperlink_parts;
use crate::terminal_hyperlinks::osc8_hyperlink;
use pretty_assertions::assert_eq;
use ratatui::buffer::Buffer;
use ratatui::buffer::CellDiffOption;
use ratatui::buffer::CellWidth;
use ratatui::layout::Position;
use ratatui::layout::Rect;
use ratatui::style::Color;
use ratatui::style::Modifier;
use serde::Deserialize;
use serde_json::Value;
use serde_json::json;
use std::collections::BTreeMap;
use std::num::NonZeroU16;
use syntect::highlighting::Theme;

const FIXTURE_DIR: &str = "tests/fixtures/ui_tree";

struct Fixture {
    input: Value,
    variants: BTreeMap<String, Variant>,
}

struct Variant {
    viewport: (u16, u16),
    input: Option<Value>,
    expected: Snapshot,
    has_styles: bool,
}

#[derive(Debug, PartialEq, Eq)]
struct Snapshot {
    rows: Vec<String>,
    styles: Vec<CellStyle>,
}

impl Snapshot {
    fn new(mut rows: Vec<String>, styles: Vec<CellStyle>) -> Self {
        for row in &mut rows {
            row.truncate(row.trim_end_matches(' ').len());
        }
        while rows.last().is_some_and(String::is_empty) {
            rows.pop();
        }
        Self { rows, styles }
    }
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct CellStyle {
    at: (u16, u16),
    text: String,
    fg: Option<String>,
    bg: Option<String>,
    #[serde(default)]
    modifiers: Vec<String>,
    href: Option<String>,
}

fn parse_fixture(source: &str) -> Result<Fixture, String> {
    let mut lines = source.lines();
    let mut input = None;
    let mut variants: BTreeMap<String, Variant> = BTreeMap::new();
    let mut current = None;
    while let Some(heading) = lines.find(|line| !line.trim().is_empty()) {
        let fence = lines
            .find(|line| !line.trim().is_empty())
            .and_then(|line| {
                let fence = line
                    .strip_suffix("json")
                    .or_else(|| line.strip_suffix("text"))
                    .unwrap_or(line);
                (fence.len() >= 3 && fence.bytes().all(|byte| byte == b'`')).then_some(fence)
            })
            .ok_or_else(|| format!("{heading}: expected an opening code fence"))?;
        let mut rows = Vec::new();
        loop {
            match lines.next() {
                Some(line) if line == fence => break,
                Some(line) => rows.push(line),
                None => return Err(format!("{heading}: missing closing code fence")),
            }
        }
        let parse_json =
            || serde_json::from_str(&rows.join("\n")).map_err(|err| format!("{heading}: {err}"));
        match heading {
            "# Input" if input.is_none() && variants.is_empty() => {
                input = Some(parse_json()?);
            }
            "## Input" | "## Styles" => {
                let variant = current
                    .as_ref()
                    .and_then(|name| variants.get_mut(name))
                    .ok_or_else(|| format!("{heading}: expected a Render section first"))?;
                match heading {
                    "## Input" if variant.input.is_none() => variant.input = Some(parse_json()?),
                    "## Styles" if !variant.has_styles => {
                        variant.expected.styles = serde_json::from_str(&rows.join("\n"))
                            .map_err(|err| format!("{heading}: {err}"))?;
                        variant.has_styles = true;
                    }
                    _ => return Err(format!("{heading}: duplicate section")),
                }
            }
            _ => {
                if input.is_none() {
                    return Err("expected # Input before the first Render section".into());
                }
                let render = heading
                    .strip_prefix("# Render(")
                    .ok_or_else(|| format!("unexpected heading {heading}"))?;
                let (viewport, name) = render
                    .split_once(')')
                    .ok_or_else(|| format!("{heading}: expected a closing parenthesis"))?;
                let (width, height) = viewport
                    .split_once(',')
                    .ok_or_else(|| format!("{heading}: expected width,height"))?;
                let dimension = |part: &str| {
                    part.trim()
                        .parse::<u16>()
                        .map_err(|err| format!("{heading}: {err}"))
                };
                let name = if name.is_empty() {
                    "default"
                } else {
                    name.strip_prefix(' ').ok_or_else(|| {
                        format!("{heading}: expected a space before the variant name")
                    })?
                };
                let previous = variants.insert(
                    name.to_owned(),
                    Variant {
                        viewport: (dimension(width)?, dimension(height)?),
                        input: None,
                        expected: Snapshot::new(
                            rows.into_iter().map(str::to_owned).collect(),
                            Vec::new(),
                        ),
                        has_styles: false,
                    },
                );
                if previous.is_some() {
                    return Err(format!("{heading}: duplicate variant {name}"));
                }
                current = Some(name.to_owned());
            }
        }
    }
    Ok(Fixture {
        input: input.ok_or("missing # Input")?,
        variants,
    })
}

fn fixture_names() -> Vec<String> {
    let mut names: Vec<_> = if codex_utils_cargo_bin::runfiles_available() {
        // Bazel's manifest lists files, including on Windows where no runfiles
        // directory is available. Resolve paths through the normal runfile helper.
        let Some(package) = option_env!("BAZEL_PACKAGE") else {
            panic!("Bazel runfiles require a Bazel package");
        };
        let prefix = format!("_main/{package}/{FIXTURE_DIR}/");
        let manifest = std::env::var_os("RUNFILES_MANIFEST_FILE").expect("Bazel runfiles manifest");
        std::fs::read_to_string(manifest)
            .unwrap()
            .lines()
            .filter_map(|line| line.split_whitespace().next())
            .filter_map(|key| key.strip_prefix(&prefix))
            .filter(|name| name.ends_with(".md") && !name.contains('/'))
            .map(str::to_owned)
            .collect()
    } else {
        let directory = codex_utils_cargo_bin::find_resource!(FIXTURE_DIR).unwrap();
        std::fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap())
            .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "md"))
            .map(|entry| entry.file_name().into_string().unwrap())
            .collect()
    };
    names.sort_unstable();
    assert!(!names.is_empty(), "no UI Tree fixtures found");
    names
}

#[test]
fn explicit_blank_padding_matches_omitted_padding() {
    let source = "# Input\n```\n{}\n```\n\n# Render(4,4)\n```\n a  \n    \n b\n    \n```\n";
    let fixture = parse_fixture(source).unwrap();
    assert_eq!(fixture.variants["default"].expected.rows, [" a", "", " b"]);
}

#[test]
#[should_panic(expected = "malformed OSC 8")]
fn rejects_unclosed_hyperlink() {
    let mut buffer = Buffer::empty(Rect::new(0, 0, 1, 1));
    buffer[(0, 0)]
        .set_symbol("\x1b]8;;https://example.com\x07x")
        .set_diff_option(CellDiffOption::ForcedWidth(NonZeroU16::MIN));
    snapshot(&buffer);
}

#[test]
#[should_panic(expected = "incorrect width for glyph")]
fn rejects_linked_glyph_that_claims_the_next_blank_cell() {
    let mut buffer = Buffer::empty(Rect::new(0, 0, 2, 1));
    buffer[(0, 0)]
        .set_symbol(&osc8_hyperlink("https://example.com", "R"))
        .set_diff_option(CellDiffOption::ForcedWidth(NonZeroU16::new(2).unwrap()));
    snapshot(&buffer);
}

#[test]
#[should_panic(expected = "extends past the row")]
fn rejects_cell_that_spills_into_the_next_row() {
    let mut buffer = Buffer::empty(Rect::new(0, 0, 1, 2));
    buffer[(0, 0)]
        .set_symbol("b")
        .set_diff_option(CellDiffOption::ForcedWidth(NonZeroU16::new(2).unwrap()));
    snapshot(&buffer);
}

#[test]
fn render_fixtures() {
    for name in fixture_names() {
        let resource = format!("{FIXTURE_DIR}/{name}");
        let path = codex_utils_cargo_bin::find_resource!(resource).unwrap();
        let source = std::fs::read_to_string(&path).unwrap();
        let fixture = parse_fixture(&source).unwrap_or_else(|err| panic!("{name}: {err}"));
        assert!(!fixture.variants.is_empty(), "{name}: no variants");
        let stem = name.strip_suffix(".md").unwrap();
        for (variant_name, variant) in fixture.variants {
            for slug in [stem, variant_name.as_str()] {
                assert!(
                    slug.split('-').all(|word| !word.is_empty()
                        && word
                            .bytes()
                            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())),
                    "{name}: invalid fixture or variant name {slug}"
                );
            }
            let id = format!("{stem}--{variant_name}");
            check(
                &id,
                variant.input.as_ref().unwrap_or(&fixture.input),
                &variant,
            );
        }
    }
}

fn snapshot(buffer: &Buffer) -> Snapshot {
    let mut rows = Vec::new();
    let mut styles: Vec<CellStyle> = Vec::new();
    for row in 0..buffer.area.height {
        let mut column = 0;
        let mut text = String::new();
        let mut previous = None;
        while column < buffer.area.width {
            let cell = &buffer[(column, row)];
            let width = cell.cell_width().max(1);
            assert!(
                width <= buffer.area.width - column,
                "cell at ({column}, {row}) with width {width} extends past the row"
            );
            let (glyph, href) = cell_text_and_href(cell.symbol());
            assert_eq!(
                width,
                glyph.cell_width().max(1),
                "incorrect width for glyph {glyph:?} at ({column}, {row})"
            );
            text.push_str(glyph);
            let style = (cell.fg, cell.bg, cell.modifier, href);
            if style != (Color::Reset, Color::Reset, Modifier::empty(), None) {
                if previous == Some(style) {
                    styles.last_mut().unwrap().text.push_str(glyph);
                } else {
                    let color = |color: Color| {
                        (color != Color::Reset).then(|| color.to_string().to_ascii_lowercase())
                    };
                    styles.push(CellStyle {
                        at: (column, row),
                        text: glyph.to_owned(),
                        fg: color(cell.fg),
                        bg: color(cell.bg),
                        modifiers: cell
                            .modifier
                            .iter_names()
                            .map(|(name, _)| name.to_owned())
                            .collect(),
                        href: href.map(str::to_owned),
                    });
                }
            }
            previous = Some(style);
            column += width;
        }
        rows.push(text);
    }
    Snapshot::new(rows, styles)
}

fn cell_text_and_href(symbol: &str) -> (&str, Option<&str>) {
    let (text, href) = match osc8_hyperlink_parts(symbol) {
        Some((href, text)) => (text, Some(href)),
        None => (symbol, None),
    };
    assert!(
        !text.contains(['\x1b', '\x07']) && href.is_none_or(|href| !href.contains('\x1b')),
        "malformed OSC 8 annotation in {symbol:?}"
    );
    (text, href)
}

fn check(id: &str, input: &Value, variant: &Variant) {
    let (width, height) = variant.viewport;
    assert!(width > 0 && height > 0, "{id}: viewport must be nonempty");
    let theme = Theme::default();
    let tree = input.to_string().parse::<UiTree>().unwrap().prepare();
    let area = Rect::new(0, 0, width, height);
    let mut actual = Buffer::empty(area);
    tree.render(area, &theme, &mut actual, /*plain_style*/ None);

    let snapshot = snapshot(&actual);
    assert_eq!(snapshot, variant.expected, "{id}");
    let viewport = Rect::new(2, 1, width, height);
    let surround = Rect::new(0, 0, viewport.right() + 2, viewport.bottom() + 1);
    let mut guard = Buffer::empty(surround);
    let mut translated = guard.clone();
    for y in 0..surround.height {
        for x in 0..surround.width {
            if viewport.contains(Position::new(x, y)) {
                translated[(x, y)] = actual[(x - viewport.x, y - viewport.y)].clone();
            } else {
                guard[(x, y)].set_symbol("#").set_fg(Color::Magenta);
                translated[(x, y)] = guard[(x, y)].clone();
            }
        }
    }
    tree.render(viewport, &theme, &mut guard, /*plain_style*/ None);
    assert_eq!(
        guard, translated,
        "{id}: viewport origin or surrounding cells"
    );
}

#[test]
fn complete_non_stretching_text_is_height_independent() {
    let theme = Theme::default();
    for label in ["X", "界X", "A B", "A\nB"] {
        for max_lines in [1, 2, 3] {
            let input = json!({"type":"text","props":{"maxLines":max_lines},"children":[
                {"type":"bold","children":[label]}
            ]});
            let tree = input.to_string().parse::<UiTree>().unwrap().prepare();
            for width in 1..=6 {
                let area = Rect::new(0, 0, width, 4);
                let render_at = |area| {
                    let mut buffer = Buffer::empty(area);
                    tree.render(area, &theme, &mut buffer, /*plain_style*/ None);
                    buffer
                };
                let tall = render_at(area);
                let full_size = tree.measure(area.as_size());
                // A spare row in the reference establishes that its height is not viewport-clipped.
                assert!(full_size.height < area.height, "{input}, width {width}");
                for height in full_size.height.max(1)..area.height {
                    let shorter = Rect::new(0, 0, width, height);
                    let len = usize::from(width) * usize::from(height);
                    assert_eq!(
                        tree.measure(shorter.as_size()),
                        full_size,
                        "{input}, {shorter:?}"
                    );
                    assert_eq!(
                        render_at(shorter).content,
                        tall.content[..len],
                        "{input}, {shorter:?}"
                    );
                }
            }
        }
    }
}
