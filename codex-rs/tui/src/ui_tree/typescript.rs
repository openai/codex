//! Export the rendering types shared by UI extension providers.

use super::UiTree;
use std::fmt::Write as _;
use std::path::Path;
use ts_rs::TS;

pub(crate) fn reference(output: &Path) -> color_eyre::Result<String> {
    UiTree::export_all_to(output)?;
    let mut generated = std::fs::read_to_string(output.join("ui-extensions.d.ts"))?;
    generated.push('\n');
    for name in [
        "Text",
        "Bold",
        "Italic",
        "Underline",
        "Link",
        "Row",
        "Col",
        "Box",
        "List",
        "ListItem",
        "Badge",
        "Icon",
        "Spacer",
        "Code",
    ] {
        let tag = if name == "ListItem" {
            "list-item".to_owned()
        } else {
            name.to_ascii_lowercase()
        };
        writeln!(
            generated,
            "export type {name}Element = Extract<Element, {{ type: \"{tag}\" }}>;"
        )?;
    }

    // Column boxes must exclude row-only props even when direction is dynamic.
    generated.push_str("type BoxColumnProps = ColProps & { [K in Exclude<keyof RowProps, keyof ColProps>]?: never };\n");
    generated.push_str(
        "export type ThemeColor = Extract<Color, \"primary\" | \"surface\" | \"accent\">;\n\
         export type AnsiColor = Exclude<Color, ThemeColor | StatusColor | HexRgb>;\n",
    );

    Ok(generated)
}
