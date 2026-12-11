#![cfg(test)]
//! Compare or update fixture snapshots of rendered UI Tree text and styling.

use super::UiTree;
use crate::custom_terminal::osc8_hyperlink_parts;
use crate::terminal_hyperlinks::osc8_hyperlink;
use crate::terminal_palette::DefaultColors;
use crate::terminal_palette::with_test_palette;
use pretty_assertions::assert_eq;
use ratatui::buffer::Buffer;
use ratatui::buffer::CellDiffOption;
use ratatui::buffer::CellWidth;
use ratatui::layout::Position;
use ratatui::layout::Rect;
use ratatui::style::Color;
use ratatui::style::Modifier;
use ratatui::style::Style;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use serde_json::json;
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::num::NonZeroU16;
use std::ops::Range;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use syntect::highlighting::Theme;

#[path = "generated_tests.rs"]
mod generated_tests;

const FIXTURE_DIR: &str = "tests/fixtures/ui_tree";

struct Fixture {
    input: Value,
    variants: BTreeMap<String, Variant>,
}

struct Variant {
    viewport: (u16, u16),
    input: Option<Value>,
    expected: Snapshot,
    blake3: String,
    render_section: Section,
    styles_section: Option<Section>,
}

#[derive(Clone, Copy)]
struct Section {
    heading: usize,
    opening: usize,
    closing: usize,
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

#[derive(Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
struct CellStyle {
    at: (u16, u16),
    text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    fg: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bg: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    modifiers: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    href: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Compare,
    Baseline,
    Update,
}

struct FixtureUpdate {
    path: PathBuf,
    source: String,
    variants: Vec<(String, Variant, Snapshot)>,
}

fn parse_fixture(source: &str) -> Result<Fixture, String> {
    let mut lines = source.lines().enumerate();
    let mut input = None;
    let mut variants: BTreeMap<String, Variant> = BTreeMap::new();
    let mut current = None;
    while let Some((heading_line, heading)) = lines.find(|(_, line)| !line.trim().is_empty()) {
        let (opening, fence) = lines
            .find(|(_, line)| !line.trim().is_empty())
            .and_then(|(opening, line)| {
                let fence = line
                    .strip_suffix("json")
                    .or_else(|| line.strip_suffix("text"))
                    .unwrap_or(line);
                (fence.len() >= 3 && fence.bytes().all(|byte| byte == b'`'))
                    .then_some((opening, fence))
            })
            .ok_or_else(|| format!("{heading}: expected an opening code fence"))?;
        let mut rows = Vec::new();
        let closing = loop {
            match lines.next() {
                Some((closing, line)) if line == fence => break closing,
                Some((_, line)) => rows.push(line),
                None => return Err(format!("{heading}: missing closing code fence")),
            }
        };
        let section = Section {
            heading: heading_line,
            opening,
            closing,
        };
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
                    "## Styles" if variant.styles_section.is_none() => {
                        variant.expected.styles = serde_json::from_str(&rows.join("\n"))
                            .map_err(|err| format!("{heading}: {err}"))?;
                        variant.styles_section = Some(section);
                    }
                    _ => return Err(format!("{heading}: duplicate section")),
                }
            }
            _ => {
                if input.is_none() {
                    return Err("expected # Input before the first Render section".into());
                }
                let (render, blake3) = heading
                    .strip_prefix("# Render(")
                    .and_then(|heading| heading.split_once(" @ "))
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
                if blake3.len() != 64
                    || !blake3
                        .bytes()
                        .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
                {
                    return Err(format!("{heading}: expected a lowercase BLAKE3 digest"));
                }
                let previous = variants.insert(
                    name.to_owned(),
                    Variant {
                        viewport: (dimension(width)?, dimension(height)?),
                        input: None,
                        expected: Snapshot::new(
                            rows.into_iter().map(str::to_owned).collect(),
                            Vec::new(),
                        ),
                        blake3: blake3.to_owned(),
                        render_section: section,
                        styles_section: None,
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

fn fixture_names(directory: &str) -> Vec<String> {
    let mut names: Vec<_> = if codex_utils_cargo_bin::runfiles_available() {
        // Bazel's manifest lists files, including on Windows where no runfiles
        // directory is available. Resolve paths through the normal runfile helper.
        let Some(package) = option_env!("BAZEL_PACKAGE") else {
            panic!("Bazel runfiles require a Bazel package");
        };
        let prefix = format!("_main/{package}/{directory}/");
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
        let directory = codex_utils_cargo_bin::find_resource!(directory).unwrap();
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
    let source = format!(
        "# Input\n```\n{{}}\n```\n\n# Render(4,4) @ {}\n```\n a  \n    \n b\n    \n```\n",
        "0".repeat(64)
    );
    let fixture = parse_fixture(&source).unwrap();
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

fn regeneration_requested(value: Option<&OsStr>) -> bool {
    match value {
        None => false,
        Some(value) if value == "0" => false,
        Some(value) if value == "1" => true,
        Some(_) => panic!("UI_TREE_REGENERATE must be 0 or 1"),
    }
}

#[test]
fn regeneration_requires_explicit_opt_in() {
    assert!(!regeneration_requested(/*value*/ None));
    assert!(!regeneration_requested(Some(OsStr::new("0"))));
    assert!(regeneration_requested(Some(OsStr::new("1"))));
}

#[test]
#[should_panic(expected = "UI_TREE_REGENERATE must be 0 or 1")]
fn rejects_invalid_regeneration_setting() {
    regeneration_requested(Some(OsStr::new("false")));
}

// Refresh can run before new fixtures have terminal or browser expectations.
#[test]
#[ignore = "export the resolved inputs for a deliberate browser refresh"]
fn export_react_inputs() {
    let path = std::env::var_os("UI_TREE_REACT_INPUTS").expect("set UI_TREE_REACT_INPUTS");
    let mut samples = BTreeMap::new();
    for name in fixture_names(FIXTURE_DIR) {
        let resource = format!("{FIXTURE_DIR}/{name}");
        let file = codex_utils_cargo_bin::find_resource!(resource).unwrap();
        let fixture = parse_fixture(&std::fs::read_to_string(file).unwrap()).unwrap();
        let stem = name.strip_suffix(".md").unwrap();
        for (variant_name, variant) in fixture.variants {
            let id = format!("{stem}--{variant_name}");
            let sample = json!({
                "input": variant.input.as_ref().unwrap_or(&fixture.input),
                "terminal": variant.viewport,
            });
            assert!(
                samples.insert(id.clone(), sample).is_none(),
                "duplicate {id}"
            );
        }
    }
    std::fs::write(path, serde_json::to_vec(&samples).unwrap()).unwrap();
}

#[test]
fn render_fixtures() {
    let update = regeneration_requested(std::env::var_os("UI_TREE_REGENERATE").as_deref());
    let temporary = update.then(|| {
        assert!(
            !codex_utils_cargo_bin::runfiles_available(),
            "regenerate fixtures with `just test` from a Cargo checkout"
        );
        tempfile::tempdir().unwrap()
    });
    let output = temporary
        .as_ref()
        .map(|dir| dir.path().join("captures"))
        .or_else(|| std::env::var_os("UI_TREE_REVIEW_OUTPUT").map(PathBuf::from))
        .or_else(|| {
            std::env::var_os("TEST_UNDECLARED_OUTPUTS_DIR")
                .map(|dir| PathBuf::from(dir).join("ui-tree-review"))
        });
    let mode = if update {
        Mode::Update
    } else if output.is_some() && std::env::var_os("UI_TREE_BASELINE_PREVIEWS").is_some() {
        Mode::Baseline
    } else {
        Mode::Compare
    };
    // Bazel hands these same captures to the read-only CI verifier.
    let local = mode == Mode::Compare && !codex_utils_cargo_bin::runfiles_available();
    let scratch = (local && output.is_none()).then(|| tempfile::tempdir().unwrap());
    let output = output.or_else(|| scratch.as_ref().map(|dir| dir.path().to_owned()));
    if let Some(dir) = &output {
        std::fs::create_dir_all(dir).unwrap();
        // An interrupted run must never leave a previous inventory looking complete.
        let inventory = dir.join("expected.json");
        if inventory.exists() {
            std::fs::remove_file(inventory).unwrap();
        }
    }
    let mut discovered = Vec::new();
    let mut failures = Vec::new();
    let mut updates = Vec::new();
    let directory = if mode == Mode::Baseline {
        "tests/fixtures/ui_tree_before"
    } else {
        FIXTURE_DIR
    };
    for name in fixture_names(directory) {
        let resource = format!("{directory}/{name}");
        let path = codex_utils_cargo_bin::find_resource!(resource).unwrap();
        let source = std::fs::read_to_string(&path).unwrap();
        let fixture = parse_fixture(&source).unwrap_or_else(|err| panic!("{name}: {err}"));
        assert!(!fixture.variants.is_empty(), "{name}: no variants");
        let stem = name.strip_suffix(".md").unwrap();
        let mut variants = Vec::new();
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
            discovered.push(id.clone());
            if mode == Mode::Baseline {
                // Only the advisory preview step reads base snapshots. Reconstruct
                // their cells without parsing the input with the candidate renderer.
                let (width, height) = variant.viewport;
                let expected = expected_buffer(&id, Rect::new(0, 0, width, height), &variant);
                write_capture(
                    output.as_deref().unwrap(),
                    &id,
                    variant.input.as_ref().unwrap_or(&fixture.input),
                    &variant,
                    &expected,
                    &expected,
                    &BTreeMap::new(),
                );
                continue;
            }

            // Assertion diagnostics still go through the test panic hook. Finish
            // collecting the other variants before failing the test and report.
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                // Theme fallbacks for code and badges must be identical in local
                // terminals and in headless CI.
                with_test_palette(
                    Some(DefaultColors {
                        fg: Some((238, 238, 238)),
                        bg: (24, 24, 24),
                    }),
                    || {
                        check(
                            &id,
                            variant.input.as_ref().unwrap_or(&fixture.input),
                            &variant,
                            mode,
                            output.as_deref(),
                        )
                    },
                )
            }));
            let actual = match result {
                Ok(snapshot) => snapshot,
                Err(error) => {
                    if let Some(dir) = &output {
                        // A malformed expected span can fail before we have cells.
                        // Keep that variant visible alongside the successful captures.
                        let path = dir.join(format!("{id}.json"));
                        let mut capture: Value = if path.exists() {
                            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap()
                        } else {
                            json!({"id":id})
                        };
                        let message = error
                            .downcast_ref::<String>()
                            .map(String::as_str)
                            .or_else(|| error.downcast_ref::<&str>().copied())
                            .unwrap_or("fixture assertion failed");
                        capture["failure"] = json!(message);
                        std::fs::write(path, serde_json::to_vec(&capture).unwrap()).unwrap();
                    }
                    failures.push(id);
                    continue;
                }
            };
            if update {
                variants.push((id, variant, actual));
            }
        }
        if update {
            updates.push(FixtureUpdate {
                path,
                source,
                variants,
            });
        }
    }
    // Include failed variants so a partial report can name every missing capture.
    if let Some(dir) = &output {
        std::fs::write(
            dir.join("expected.json"),
            serde_json::to_vec(&discovered).unwrap(),
        )
        .unwrap();
    }
    assert!(failures.is_empty(), "failed UI Tree fixtures: {failures:?}");
    if local {
        let script =
            codex_utils_cargo_bin::find_resource!("tools/ui_tree/fixture_layout.py").unwrap();
        let result = Command::new(if cfg!(windows) { "python" } else { "python3" })
            .arg(script)
            .arg("--captures")
            .arg(output.unwrap())
            .output()
            .expect("run the offline UI Tree verifier with Python 3");
        assert!(
            result.status.success(),
            "{}{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
    }
    if let Some(temporary) = temporary {
        let digests = preview_digests(temporary.path());
        for fixture in updates {
            update_fixture(fixture, &digests);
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

fn expected_buffer(id: &str, area: Rect, variant: &Variant) -> Buffer {
    let mut buffer = Buffer::empty(area);
    assert!(
        variant.expected.rows.len() <= usize::from(area.height),
        "{id}: too many expected rows"
    );
    for (row, text) in variant.expected.rows.iter().enumerate() {
        assert!(
            text.cell_width() <= area.width,
            "{id}: expected text exceeds the viewport"
        );
        buffer.set_string(0, row as u16, text, Style::default());
    }
    for span in &variant.expected.styles {
        let (x, y) = span.at;
        let width = span.text.cell_width();
        let end = x.checked_add(width).unwrap();
        assert!(
            width > 0 && end <= area.width && y < area.height,
            "{id}: style exceeds the viewport"
        );

        let mut column = 0;
        while column < x {
            column += buffer[(column, y)].cell_width().max(1);
        }
        assert_eq!(column, x, "{id}: style starts inside a glyph");
        let mut cells = Vec::new();
        let mut text = String::new();
        while column < end {
            let cell = &buffer[(column, y)];
            let width = NonZeroU16::new(cell.cell_width().max(1)).unwrap();
            text.push_str(cell_text_and_href(cell.symbol()).0);
            cells.push((column, width));
            column += width.get();
        }
        assert_eq!(column, end, "{id}: style ends inside a glyph");
        assert_eq!(text, span.text, "{id}: styled text at ({x}, {y})");

        let mut style = Style::default();
        if let Some(fg) = &span.fg {
            style = style.fg(fg.parse().unwrap());
        }
        if let Some(bg) = &span.bg {
            style = style.bg(bg.parse().unwrap());
        }
        for modifier in &span.modifiers {
            style = style.add_modifier(Modifier::from_name(modifier).unwrap());
        }
        for (column, width) in cells {
            let cell = &mut buffer[(column, y)];
            cell.set_style(style);
            if let Some(href) = &span.href {
                let linked = osc8_hyperlink(href, cell_text_and_href(cell.symbol()).0);
                cell.set_symbol(&linked)
                    .set_diff_option(CellDiffOption::ForcedWidth(width));
            }
        }
    }
    buffer
}

fn check(
    id: &str,
    input: &Value,
    variant: &Variant,
    mode: Mode,
    output: Option<&Path>,
) -> Snapshot {
    let (width, height) = variant.viewport;
    assert!(width > 0 && height > 0, "{id}: viewport must be nonempty");
    let theme = Theme::default();
    let parsed = input
        .to_string()
        .parse::<UiTree>()
        .unwrap_or_else(|err| panic!("{id}: {err}"));
    let tree = parsed.clone().prepare();
    let area = Rect::new(0, 0, width, height);
    let mut actual = Buffer::empty(area);
    let (layout, slots) = tree.traced_layout(area.as_size(), input);
    layout.paint(area, &theme, &mut actual, /*plain_style*/ None);

    let snapshot = snapshot(&actual);
    if let Some(directory) = output {
        // The HTML report shows cells side by side. In update mode the captures
        // only supply the rasterizer, and the old rows may exceed the new viewport.
        let expected = if mode == Mode::Update {
            actual.clone()
        } else {
            expected_buffer(id, area, variant)
        };
        write_capture(directory, id, input, variant, &expected, &actual, &slots);
    }

    assert_render_reuse(&parsed, &actual, &theme, id);
    verify_render(
        id,
        mode,
        &variant.expected,
        &snapshot,
        &actual,
        |viewport, buffer| {
            tree.render(viewport, &theme, buffer, /*plain_style*/ None);
        },
    );
    snapshot
}

fn verify_render(
    id: &str,
    mode: Mode,
    expected: &Snapshot,
    rendered: &Snapshot,
    actual: &Buffer,
    paint: impl FnOnce(Rect, &mut Buffer),
) {
    if mode == Mode::Compare {
        assert_eq!(rendered, expected, "{id}");
    }
    // Translation and containment must hold even when accepting new expectations.
    let (guard, translated) = translated_buffers(actual, paint);
    assert_eq!(
        guard, translated,
        "{id}: viewport origin or surrounding cells"
    );
}

// A blank surround would hide a renderer that clears cells outside the viewport.
fn translated_buffers(actual: &Buffer, paint: impl FnOnce(Rect, &mut Buffer)) -> (Buffer, Buffer) {
    let viewport = Rect::new(2, 1, actual.area.width, actual.area.height);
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
    paint(viewport, &mut guard);
    (guard, translated)
}

#[test]
fn clearing_a_surrounding_cell_is_observable() {
    let blank = Buffer::empty(Rect::new(0, 0, 1, 1));
    let (painted, expected) = translated_buffers(&blank, |_, buffer| {
        buffer[(0, 0)].reset();
    });
    assert_ne!(painted, expected);
}

#[test]
#[should_panic(expected = "viewport origin or surrounding cells")]
fn regeneration_rejects_paint_outside_the_viewport() {
    let mut actual = Buffer::empty(Rect::new(0, 0, 1, 1));
    actual[(0, 0)].set_symbol("A");
    let rendered = snapshot(&actual);
    verify_render(
        "origin",
        Mode::Update,
        &rendered,
        &rendered,
        &actual,
        |_, buffer| {
            // Simulate a renderer that ignores the viewport origin.
            buffer[(0, 0)].set_symbol("A");
        },
    );
}

fn write_capture(
    directory: &Path,
    id: &str,
    input: &Value,
    variant: &Variant,
    expected: &Buffer,
    actual: &Buffer,
    slots: &BTreeMap<String, [usize; 2]>,
) {
    let (width, height) = variant.viewport;
    let difference = expected
        .content
        .iter()
        .zip(&actual.content)
        .position(|(want, got)| want != got);
    let capture = json!({
        "slots": slots,
        "id": id, "digest": variant.blake3, "input": input, "width": width, "height": height,
        "expected": review_cells(expected), "actual": review_cells(actual), "difference": difference,
    });
    std::fs::write(
        directory.join(format!("{id}.json")),
        serde_json::to_vec(&capture).unwrap(),
    )
    .unwrap();
}

fn preview_digests(directory: &Path) -> BTreeMap<String, String> {
    #[derive(Deserialize)]
    struct Preview {
        digest: String,
    }
    #[derive(Deserialize)]
    struct Previews {
        cases: BTreeMap<String, Preview>,
    }
    let script = codex_utils_cargo_bin::find_resource!("tools/ui_tree/ui_tree_previews.py")
        .expect("UI Tree preview rasterizer");
    let previews = directory.join("previews");
    let status = Command::new("uv")
        .args([
            "run",
            "--no-project",
            "--with",
            "blake3==1.0.8",
            "--with",
            "Pillow==12.1.1",
            "python",
        ])
        .arg(script)
        .arg("--captures")
        .arg(directory.join("captures"))
        .args(["--revision", "local"])
        .arg(&previews)
        .status()
        .expect("run the UI Tree preview rasterizer with uv");
    assert!(
        status.success(),
        "UI Tree preview rasterizer failed: {status}"
    );
    let rendered: Previews =
        serde_json::from_slice(&std::fs::read(previews.join("captures.json")).unwrap()).unwrap();
    rendered
        .cases
        .into_iter()
        .map(|(id, preview)| (id, preview.digest))
        .collect()
}

fn update_fixture(fixture: FixtureUpdate, digests: &BTreeMap<String, String>) {
    let mut lines: Vec<_> = fixture
        .source
        .split_inclusive('\n')
        .map(str::to_owned)
        .collect();
    let mut edits: Vec<(Range<usize>, Vec<String>)> = Vec::new();
    for (id, variant, actual) in fixture.variants {
        let Section {
            heading,
            opening,
            closing,
        } = variant.render_section;
        let newline = if lines[heading].ends_with("\r\n") {
            "\r\n"
        } else {
            "\n"
        };
        let digest = &digests[&id];
        if variant.blake3 != *digest {
            let prefix = lines[heading].rsplit_once(" @ ").unwrap().0;
            lines[heading] = format!("{prefix} @ {digest}{newline}");
        }
        if variant.expected.rows != actual.rows {
            let old_fence = lines[closing].trim_end_matches(['\r', '\n']);
            let fence_len = actual
                .rows
                .iter()
                .filter(|row| row.bytes().all(|byte| byte == b'`'))
                .map(|row| row.len() + 1)
                .max()
                .unwrap_or_default()
                .max(old_fence.len());
            let fence = "`".repeat(fence_len);
            let language = lines[opening][old_fence.len()..].trim_end_matches(['\r', '\n']);
            let mut replaced = vec![format!("{fence}{language}{newline}")];
            replaced.extend(actual.rows.iter().map(|row| format!("{row}{newline}")));
            replaced.push(format!("{fence}{newline}"));
            edits.push((opening..closing + 1, replaced));
        }
        if variant.expected.styles != actual.styles {
            let mut rows = vec![format!("[{newline}")];
            for (index, style) in actual.styles.iter().enumerate() {
                let entry = serde_json::to_string(style).unwrap();
                let comma = if index + 1 == actual.styles.len() {
                    ""
                } else {
                    ","
                };
                rows.push(format!("  {entry}{comma}{newline}"));
            }
            rows.push(format!("]{newline}"));
            match variant.styles_section {
                Some(section) if actual.styles.is_empty() => {
                    let mut start = section.heading;
                    if start > 0 && lines[start - 1].trim().is_empty() {
                        start -= 1;
                    }
                    edits.push((start..section.closing + 1, Vec::new()));
                }
                Some(section) => edits.push((section.opening + 1..section.closing, rows)),
                None => {
                    let mut section =
                        vec![format!("{newline}## Styles{newline}{newline}```{newline}")];
                    section.extend(rows);
                    section.push(format!("```{newline}"));
                    edits.push((closing + 1..closing + 1, section));
                }
            }
        }
    }
    // Apply later sections first so the line positions from parsing remain valid.
    edits.sort_unstable_by_key(|(range, _)| std::cmp::Reverse(range.start));
    for (range, replacement) in edits {
        lines.splice(range, replacement);
    }
    let updated = lines.concat();
    if updated != fixture.source {
        std::fs::write(fixture.path, updated).unwrap();
    }
}

fn review_cells(buffer: &Buffer) -> Vec<Value> {
    buffer
        .content
        .iter()
        .map(|cell| {
            let (text, href) = cell_text_and_href(cell.symbol());
            json!({
                "text": text,
                "href": href,
                "width": cell.cell_width(),
                "fg": cell.fg.to_string(), "bg": cell.bg.to_string(),
                "modifiers": format!("{:?}", cell.modifier),
                "cell": format!("{cell:?}"),
            })
        })
        .collect()
}

#[test]
fn complete_non_stretching_text_is_height_independent() {
    for label in ["X", "界X", "A B", "A\nB"] {
        for max_lines in [1, 2, 3] {
            let input = json!({"type":"text","props":{"maxLines":max_lines},"children":[
                {"type":"bold","children":[label]}
            ]});
            assert_complete_height_independent(&input, 1..=6, /*reference_height*/ 4);
        }
    }
}

#[test]
fn complete_nested_columns_are_height_independent() {
    let input = json!({"type":"col","props":{"gap":1},"children":[
        {"type":"col","props":{"gap":0},"children":[
            {"type":"text","children":["A\n\nB"]}
        ]},
        {"type":"text","props":{"color":"red","weight":"bold"},"children":["ok"]}
    ]});
    assert_complete_height_independent(&input, [2, 4, 8], /*reference_height*/ 8);
}

fn assert_complete_height_independent(
    input: &Value,
    widths: impl IntoIterator<Item = u16>,
    reference_height: u16,
) {
    let theme = Theme::default();
    let tree = input.to_string().parse::<UiTree>().unwrap().prepare();
    let render_at = |area| {
        let mut buffer = Buffer::empty(area);
        tree.render(area, &theme, &mut buffer, /*plain_style*/ None);
        buffer
    };
    for width in widths {
        let area = Rect::new(0, 0, width, reference_height);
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

#[test]
fn nested_clamps_repaint_after_a_resize_and_theme_change() {
    with_test_palette(/*colors*/ None, || {
        let mut first_theme = Theme::default();
        first_theme.settings.background = Some("#182840".parse().unwrap());
        let mut second_theme = Theme::default();
        second_theme.settings.background = Some("#482818".parse().unwrap());

        for depth in [1, 4, 8, 12] {
            let mut child = json!("a界 b\nsecond line\nthird line");
            for _ in 0..depth {
                child = json!({"type":"text","props":{"maxLines":2},"children":[child]});
            }
            let input = json!({"type":"row","props":{"gap":1,"background":"surface"},
                "children":[child, "!"]});
            let input = input.to_string().parse::<UiTree>().unwrap();
            for width in [3, 6, 12] {
                for height in [1, 3] {
                    let area = Rect::new(0, 0, width, height);
                    let render = |tree: &super::PreparedUiTree, area, theme: &Theme| {
                        let mut buffer = Buffer::empty(area);
                        tree.render(area, theme, &mut buffer, /*plain_style*/ None);
                        buffer
                    };
                    let reused = input.clone().prepare();
                    let before = render(&reused, area, &first_theme);
                    let fresh = render(&input.clone().prepare(), area, &second_theme);
                    assert_ne!(
                        before, fresh,
                        "depth {depth}, {area:?}: theme changes paint"
                    );
                    let (repaint, visits) =
                        super::counted_layout(|| render(&reused, area, &second_theme));
                    assert_eq!(visits, 0, "theme change repeated layout");
                    assert_eq!(
                        repaint, fresh,
                        "depth {depth}, {area:?}: repaint after theme change"
                    );
                    let alternate = Rect::new(0, 0, width + 2, height + 1);
                    reused.measure(alternate.as_size());
                    assert_eq!(
                        render(&reused, alternate, &second_theme),
                        render(&input.clone().prepare(), alternate, &second_theme),
                        "depth {depth}, {alternate:?}: intermediate resize after theme change"
                    );
                    assert_eq!(
                        render(&reused, area, &second_theme),
                        fresh,
                        "depth {depth}, {area:?}: repaint after resize"
                    );
                }
            }
        }
    });
}

#[test]
fn single_line_clamp_preserves_its_sibling_across_viewports() {
    let text = "abcdefghij";
    let input = json!({"type":"row","props":{"gap":1},"children":[
        {"type":"text","props":{"maxLines":1},"children":[text]},
        "!"
    ]});
    for width in 3..=10 {
        let retained = usize::from(width - 3);
        let row = format!("{}… !", &text[..retained]);
        for height in 1..=3 {
            let area = Rect::new(0, 0, width, height);
            let mut expected = Buffer::empty(area);
            expected.set_string(0, 0, &row, Style::default());
            assert_render_paths(&input, &expected);
        }
    }
}

#[test]
fn styled_clamp_preserves_whole_graphemes_and_marker_style() {
    for (label, widths) in [("界", [1, 3, 4]), ("e\u{301}", [1, 2, 3])] {
        let input = json!({"type":"text","props":{"color":"red","weight":"bold","maxLines":1},
            "children":[format!("a{label}{label}\nnext")]});
        let style = Style::default().fg(Color::Red).add_modifier(Modifier::BOLD);
        for (width, row) in
            widths
                .into_iter()
                .zip(["…".to_owned(), "a…".to_owned(), format!("a{label}…")])
        {
            for height in 1..=3 {
                let area = Rect::new(0, 0, width, height);
                let mut expected = Buffer::empty(area);
                expected.set_string(0, 0, &row, style);
                assert_render_paths(&input, &expected);
            }
        }
    }
}

fn assert_render_paths(input: &Value, expected: &Buffer) {
    let tree = input.to_string().parse::<UiTree>().unwrap();
    let theme = Theme::default();
    let mut fresh = Buffer::empty(expected.area);
    tree.clone()
        .prepare()
        .render(expected.area, &theme, &mut fresh, /*plain_style*/ None);
    let case = input.to_string();
    assert_eq!(
        &fresh, expected,
        "{case}, {:?}: fresh render",
        expected.area
    );
    assert_render_reuse(&tree, &fresh, &theme, &case);
}

fn assert_render_reuse(tree: &UiTree, fresh: &Buffer, theme: &Theme, case: &str) {
    let render = |tree: &super::PreparedUiTree, area| {
        let mut buffer = Buffer::empty(area);
        tree.render(area, theme, &mut buffer, /*plain_style*/ None);
        buffer
    };
    let area = fresh.area;
    let alternate = Rect::new(0, 0, area.width + 2, area.height + 1);

    for measure_area in [
        area,
        Rect::new(0, 0, area.width, alternate.height),
        alternate,
    ] {
        let measured = tree.clone().prepare();
        let size = measured.measure(measure_area.as_size());
        assert_eq!(
            &render(&measured, area),
            fresh,
            "{case}, measure at {measure_area:?}, render at {area:?}"
        );
        let (_, visits) = super::counted_layout(|| {
            assert_eq!(measured.measure(measure_area.as_size()), size);
            assert_eq!(&render(&measured, area), fresh);
        });
        assert_eq!(visits, 0, "{case}: identical frame repeated layout");
    }
    if fresh
        .content
        .iter()
        .any(|cell| osc8_hyperlink_parts(cell.symbol()).is_some())
    {
        let reused = tree.clone().prepare();
        let mut plain = render(&reused, area);
        let (_, visits) = super::counted_layout(|| {
            reused.render(area, theme, &mut plain, Some(Style::reset()));
        });
        assert_eq!(visits, 0, "{case}: plain paint repeated layout");
        assert!(
            plain
                .content
                .iter()
                .all(|cell| osc8_hyperlink_parts(cell.symbol()).is_none()),
            "{case}: plain repaint retained a hyperlink"
        );
    }
    let resized = tree.clone().prepare();
    assert_eq!(
        &render(&resized, area),
        fresh,
        "{case}, {area:?}: before resize"
    );
    assert_eq!(
        render(&resized, alternate),
        render(&tree.clone().prepare(), alternate),
        "{case}, {alternate:?}: intermediate resize"
    );
    assert_eq!(
        &render(&resized, area),
        fresh,
        "{case}, {area:?}: resize away and back"
    );
}
