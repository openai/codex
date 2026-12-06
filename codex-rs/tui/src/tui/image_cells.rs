//! Cell dimensions for terminal image previews.

type Pixels = (u32, u32);

// Bound preview raster work even if a malformed report advertises enormous cells.
fn checked_pixels(width: u16, height: u16) -> Option<Pixels> {
    let pixels = (u32::from(width), u32::from(height));
    (width > 0 && height > 0 && pixels.0 * pixels.1 <= 65_536).then_some(pixels)
}

// Windows supplies only the grid via size(). A Unix PTY (including WSL)
// may supply a grid with a zero pixel width or height.
pub(crate) fn terminal_cell_size() -> Option<Pixels> {
    let size = crossterm::terminal::window_size().ok()?;
    checked_pixels(
        size.width.checked_div(size.columns)?,
        size.height.checked_div(size.rows)?,
    )
}

#[cfg(test)]
#[path = "image_cells_tests.rs"]
mod tests;
