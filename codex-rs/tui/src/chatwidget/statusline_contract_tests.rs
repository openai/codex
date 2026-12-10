#![cfg(test)]
//! Check the installed authoring reference against the Rust types.
//! Regenerate the bundled files with `just write-ui-extensions-versioning`.

use super::StatuslineState;
use crate::bottom_pane::StatusLineItem;
use crate::ui_tree::UI_EXTENSIONS_VERSION;
use codex_protocol::protocol::RateLimitWindow;
use codex_utils_absolute_path::AbsolutePathBuf;
use pretty_assertions::assert_eq;
use std::fmt::Write as _;
use std::path::Path;
use strum::IntoEnumIterator;
use ts_rs::TS;

#[test]
fn ui_extensions_reference_in_statusline_skill() -> color_eyre::Result<()> {
    let output = tempfile::tempdir()?;
    if let Some(destination) = std::env::var_os("UPDATE_UI_EXTENSIONS_REFERENCES") {
        std::fs::write(
            Path::new(&destination).join("statusline.d.ts"),
            generate_reference(output.path())?,
        )?;
        return Ok(());
    }

    let home = AbsolutePathBuf::try_from(output.path().to_path_buf())?;
    codex_skills::install_system_skills(&home)?;
    let references =
        codex_skills::system_cache_root_dir(&home).join("create-statusline/references");
    let reference = std::fs::read_to_string(references.join("statusline.d.ts").as_path())?;
    assert_eq!(
        reference.replace("\r\n", "\n"),
        generate_reference(output.path())?,
        "run `just write-ui-extensions-versioning`",
    );
    // Providers use the version in each snapshot to look up features in this manifest.
    let manifest =
        std::fs::read_to_string(references.join("ui-extensions-versioning.json").as_path())?;
    let manifest: serde_json::Value = serde_json::from_str(&manifest)?;
    assert_eq!(manifest["version"], UI_EXTENSIONS_VERSION);
    Ok(())
}

fn generate_reference(output: &Path) -> color_eyre::Result<String> {
    StatuslineState::export_all_to(output)?;
    let mut generated = std::fs::read_to_string(output.join("statusline.d.ts"))?;
    generated.push('\n');

    // Item IDs use the same display serialization as the native field editor.
    let items = StatusLineItem::iter()
        .map(|item| serde_json::to_string(&item))
        .collect::<Result<Vec<_>, _>>()?;
    writeln!(
        generated,
        "export type StatuslineItemId = {};",
        items.join(" | ")
    )?;
    writeln!(generated, "export {}", RateLimitWindow::decl())?;
    // Keep the bundled reference self-contained for providers that copy this file.
    generated.push('\n');
    generated.push_str(&crate::ui_tree::typescript::reference(output)?);

    let mut generated = generated
        .lines()
        .map(str::trim_end)
        .collect::<Vec<_>>()
        .join("\n");
    generated.push('\n');
    Ok(generated)
}
