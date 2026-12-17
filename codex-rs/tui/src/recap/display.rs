//! Draw a full-screen animation behind live terminal text without temporary files.
//! Callers own the alternate screen and clear the placement before leaving it.

use std::io;
use std::io::Write;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use image::ExtendedColorType;
use image::ImageEncoder;
use image::codecs::png::CompressionType;
use image::codecs::png::FilterType;
use image::codecs::png::PngEncoder;

use super::ocean::HEIGHT;
use super::ocean::WIDTH;
use crate::pets;
use crate::terminal_capabilities::images::FullscreenGraphics;
use crate::tui::image_cells::terminal_cell_size;
use crate::width::AmbiguousWidth;

// Keep this placement separate from pets (0xC0DE and 0xC0DF) and
// transcript images (starting at 0xC100) when returning to Codex.
const ANIMATION_IMAGE_ID: u32 = 0xC0E0;

const ABYSS: Rgb = [3, 10, 24];
const QUADRANTS: [char; 16] = [
    ' ', '▘', '▝', '▀', '▖', '▌', '▞', '▛', '▗', '▚', '▐', '▜', '▄', '▙', '▟', '█',
];

type Rgb = [u8; 3];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Viewport {
    pub left: usize,
    pub top: usize,
    pub width: usize,
    pub height: usize,
}

pub(super) fn viewport(columns: usize, rows: usize, cell_ratio: f64) -> Viewport {
    // One source sample is three pixels across and four down in the film.
    let aspect = (WIDTH * 3) as f64 / (HEIGHT * 4) as f64;
    let rows_per_column = cell_ratio / aspect;
    let width = columns.min((rows as f64 / rows_per_column).round() as usize);
    let height = rows.min(((width as f64 * rows_per_column).round() as usize).max(1));
    Viewport {
        left: (columns - width) / 2,
        top: (rows - height) / 2,
        width,
        height,
    }
}

/// Text drawn over the ocean, with one occupied span per row in one-based terminal coordinates.
#[derive(Default)]
pub(super) struct Overlay {
    pub bytes: Vec<u8>,
    pub ambiguous_width: AmbiguousWidth,
    spans: Vec<(usize, std::ops::Range<usize>)>,
}

impl Overlay {
    pub(super) fn line(&mut self, x: usize, y: usize, color: &str, text: &str) -> io::Result<()> {
        let width = if text.contains('\x1b') {
            // Only the progress bar uses color escapes. Its blocks and digits stay narrow.
            textwrap::core::display_width(text)
        } else {
            self.ambiguous_width.measure(text)
        };
        self.spans.push((y, x..x + width));
        write!(
            self.bytes,
            "\x1b[{y};{x}H\x1b[0;{color};48;2;3;10;24m{text}"
        )
    }
}

/// Cache the shape for the current display size. Only opacity changes during the fade.
#[derive(Default)]
pub(super) struct Blossom {
    grid: (usize, usize),
    left: usize,
    top: usize,
    width: usize,
    coverage: Vec<f32>,
    opacity: f32,
}

impl Blossom {
    pub(super) fn prepare(
        &mut self,
        display: FullscreenGraphics,
        view: Viewport,
        seconds: f32,
    ) -> Option<&Self> {
        let t = ((seconds - 0.72) / 2.).clamp(0., 1.);
        if t == 0. {
            return None;
        }
        self.opacity = t * t * (3. - 2. * t);
        let grid = match display {
            FullscreenGraphics::Inline | FullscreenGraphics::Kitty => (WIDTH * 3, HEIGHT * 4),
            FullscreenGraphics::Quadrants | FullscreenGraphics::QuadrantsWithDarkGaps => {
                (view.width * 2, view.height * 2)
            }
        };
        if self.grid != grid {
            self.grid = grid;
            let sx = grid.0 as f64 / WIDTH as f64;
            let sy = grid.1 as f64 / HEIGHT as f64;
            let x = 196. * sx..276. * sx;
            let y = 42. * sy..102. * sy;
            self.left = x.start.floor() as usize;
            self.top = y.start.floor() as usize;
            self.width = x.end.ceil() as usize - self.left;
            self.coverage = crate::empty_state_animation::blossom_coverage(x, y);
        }
        Some(self)
    }

    fn paint(&self, pixel: &mut [u8], x: usize, y: usize) {
        if x < self.left || x >= self.left + self.width || y < self.top {
            return;
        }
        let index = (y - self.top) * self.width + (x - self.left);
        if let Some(coverage) = self.coverage.get(index) {
            let alpha = self.opacity * coverage;
            for (dest, src) in pixel.iter_mut().zip([247u8, 238, 211]) {
                *dest = (f32::from(*dest) + (f32::from(src) - f32::from(*dest)) * alpha) as u8;
            }
        }
    }

    fn composite(&self, frame: &[u8]) -> Vec<u8> {
        // Keep the original 3×4 ocean pixels and give the logo square pixels.
        let mut pixels = vec![0; WIDTH * 3 * HEIGHT * 4 * 3];
        let (rows, _) = pixels.as_chunks_mut::<{ WIDTH * 3 * 3 }>();
        for (y, row) in rows.iter_mut().enumerate() {
            for (x, pixel) in row.as_chunks_mut::<3>().0.iter_mut().enumerate() {
                let start = ((y / 4) * WIDTH + x / 3) * 3;
                pixel.copy_from_slice(&frame[start..start + 3]);
                self.paint(pixel, x, y);
            }
        }
        pixels
    }
}

impl FullscreenGraphics {
    pub(super) fn uses_cells(self) -> bool {
        matches!(self, Self::Quadrants | Self::QuadrantsWithDarkGaps)
    }

    pub(super) fn cell_ratio(self) -> f64 {
        terminal_cell_size()
            .map(|(width, height)| f64::from(width) / f64::from(height))
            .filter(|ratio| (0.25..=1.0).contains(ratio))
            .unwrap_or(if self == Self::Inline { 7. / 17. } else { 0.5 })
    }

    pub(super) fn clear(self, out: &mut impl Write) -> io::Result<()> {
        if self == Self::Kitty {
            out.write_all(pets::kitty_delete_image(ANIMATION_IMAGE_ID).as_bytes())?;
        }
        Ok(())
    }

    pub(super) fn draw(
        self,
        out: &mut impl Write,
        view: Viewport,
        frame: &[u8],
        blossom: Option<&Blossom>,
        overlay: &Overlay,
    ) -> io::Result<()> {
        if self.uses_cells() {
            return draw_quadrants(
                out,
                view,
                frame,
                self == Self::QuadrantsWithDarkGaps,
                blossom,
                overlay,
            );
        }
        write!(out, "\x1b[{};{}H", view.top + 1, view.left + 1)?;
        let columns = view.width as u16;
        let rows = view.height as u16;
        let mut png = Vec::new();
        let expanded;
        let (pixels, width, height, filter) = if let Some(mark) = blossom {
            expanded = mark.composite(frame);
            (
                expanded.as_slice(),
                WIDTH * 3,
                HEIGHT * 4,
                FilterType::Paeth, // codespell:ignore paeth
            )
        } else {
            (frame, WIDTH, HEIGHT, FilterType::Up)
        };
        PngEncoder::new_with_quality(&mut png, CompressionType::Fast, filter)
            .write_image(pixels, width as u32, height as u32, ExtendedColorType::Rgb8)
            .map_err(io::Error::other)?;
        if self == Self::Inline {
            let payload = STANDARD.encode(png);
            write!(
                out,
                "\x1b]1337;File=inline=1;width={columns};height={rows};preserveAspectRatio=0:{payload}\x07"
            )
        } else {
            let command = pets::kitty_transmit_png_bytes(
                &png,
                columns,
                rows,
                pets::KittyPlacement::Cursor(ANIMATION_IMAGE_ID),
            )
            .map_err(io::Error::other)?;
            // Place the picture under the live text without changing the shared pet encoder.
            out.write_all(command.replacen("a=T,", "a=T,z=-1,", 1).as_bytes())
        }
    }
}

fn draw_quadrants(
    out: &mut impl Write,
    view: Viewport,
    frame: &[u8],
    dark_gaps: bool,
    blossom: Option<&Blossom>,
    overlay: &Overlay,
) -> io::Result<()> {
    let mut foreground = None;
    let mut background = None;
    for row in 0..view.height {
        let y = view.top + row + 1;
        write!(out, "\x1b[{y};{}H", view.left + 1)?;
        // A slow terminal can display a partial frame. Leave the caption visible until
        // its replacement arrives, even when synchronized updates aren't supported.
        let span = overlay.spans.iter().find(|(line, _)| *line == y);
        for column in 0..view.width {
            let x = view.left + column + 1;
            if let Some((_, covered)) = span
                && covered.contains(&x)
            {
                if x == covered.start {
                    write!(out, "\x1b[{}C", covered.len())?;
                }
                continue;
            }
            let sample = |index: usize| {
                let x = column * 2 + (index & 1);
                let y = row * 2 + (index >> 1);
                let mut color = average(frame, x, y, view.width * 2, view.height * 2);
                if let Some(mark) = blossom {
                    mark.paint(&mut color, x, y);
                }
                color
            };
            let Cell {
                mut mask,
                mut ink,
                mut paper,
            } = quadrant(std::array::from_fn(sample));
            // Use the background for a lighter lower edge, so the terminal's
            // line spacing doesn't leave a dark seam between adjacent rows.
            let invert = if dark_gaps {
                mask != 0 && lightness(paper) > lightness(ink)
            } else {
                mask & 0b0100 != 0 && lightness(ink) > lightness(paper)
            };
            if invert {
                mask ^= 0b1111;
                std::mem::swap(&mut ink, &mut paper);
            }
            if mask != 0 && foreground != Some(ink) {
                let [r, g, b] = ink;
                write!(out, "\x1b[38;2;{r};{g};{b}m")?;
                foreground = Some(ink);
            }
            if background != Some(paper) {
                let [r, g, b] = paper;
                write!(out, "\x1b[48;2;{r};{g};{b}m")?;
                background = Some(paper);
            }
            let glyph = QUADRANTS[usize::from(mask)];
            write!(out, "{glyph}")?;
        }
    }
    Ok(())
}

fn average(frame: &[u8], x: usize, y: usize, width: usize, height: usize) -> Rgb {
    let x0 = x * WIDTH / width;
    let y0 = y * HEIGHT / height;
    let x1 = ((x + 1) * WIDTH / width).max(x0 + 1);
    let y1 = ((y + 1) * HEIGHT / height).max(y0 + 1);
    let count = (x1 - x0) * (y1 - y0);
    let mut sum = [0_usize; 3];
    for row in y0..y1 {
        for col in x0..x1 {
            let offset = (row * WIDTH + col) * 3;
            for channel in 0..3 {
                sum[channel] += usize::from(frame[offset + channel]);
            }
        }
    }
    sum.map(|total| ((total + count / 2) / count) as u8)
}

struct Cell {
    mask: u8,
    ink: Rgb,
    paper: Rgb,
}

fn lightness(color: Rgb) -> u16 {
    let [r, g, b] = color.map(u16::from);
    2 * r + 5 * g + b
}

fn quadrant(colors: [Rgb; 4]) -> Cell {
    let mut cell = Cell {
        mask: 0,
        ink: ABYSS,
        paper: colors[0],
    };
    if colors.iter().all(|pixel| *pixel == colors[0]) {
        return cell;
    }
    let mut error = i32::MAX;
    // Try each two-ink partition, keeping the bottom right in the background.
    for mask in 1..8 {
        let group = |quadrant: usize| (usize::from(mask) >> quadrant) & 1;
        let mut counts = [0; 2];
        let mut sums = [[0; 3]; 2];
        for (index, color) in colors.iter().enumerate() {
            let group = group(index);
            counts[group] += 1;
            for (sum, value) in sums[group].iter_mut().zip(color) {
                *sum += u16::from(*value);
            }
        }
        let inks: [Rgb; 2] = std::array::from_fn(|group| {
            sums[group].map(|total| ((total + counts[group] / 2) / counts[group]) as u8)
        });
        let distance = colors
            .iter()
            .enumerate()
            .map(|(index, color)| {
                let [r, g, b] = inks[group(index)].map(i32::from);
                let [cr, cg, cb] = color.map(i32::from);
                2 * (r - cr).pow(2) + 3 * (g - cg).pow(2) + (b - cb).pow(2)
            })
            .sum::<i32>();
        if distance < error {
            error = distance;
            cell = Cell {
                mask,
                ink: inks[1],
                paper: inks[0],
            };
        }
    }
    cell
}
