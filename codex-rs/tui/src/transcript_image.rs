//! Bounded local image previews for the transcript and composer.
//!
//! Only decoded local image pixels reach the terminal encoders. Previews are never source text;
//! their reserved rows belong to layout. The terminal retains visible placements and any local
//! transport files until those placements change.

pub(crate) mod background;
pub(crate) mod composer;
pub(crate) mod local;

use std::io::Write;
use std::sync::Arc;

use anyhow::Result;
use crossterm::cursor::RestorePosition;
use crossterm::cursor::SavePosition;
use crossterm::queue;
use image::DynamicImage;
use image::ImageFormat;
use image::RgbaImage;
use ratatui::layout::Rect;

use crate::image_decode::Preview;
use crate::pets::ImageProtocol;
use crate::pets::KittyPlacement;

// Separate from the two image ids reserved for pets (0xC0DE and 0xC0DF).
pub(crate) const FIRST_IMAGE_ID: u32 = 0xC100;

pub(crate) struct ImagePlacement {
    pub(crate) image: Arc<TranscriptImage>,
    pub(crate) area: Rect,
    pub(crate) first_row: usize,
    pub(crate) file: Option<tempfile::NamedTempFile>,
    pub(crate) terminal_id: Option<u32>,
}

impl ImagePlacement {
    /// Register the same pixels for another frame. The terminal owns the transport file.
    pub(crate) fn registration(&self) -> Self {
        Self {
            image: Arc::clone(&self.image),
            area: self.area,
            first_row: self.first_row,
            file: None,
            terminal_id: None,
        }
    }
}

impl PartialEq for ImagePlacement {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.image, &other.image)
            && self.area == other.area
            && self.first_row == other.first_row
    }
}

pub(crate) struct TranscriptImage {
    pub(crate) protocol: ImageProtocol,
    /// The terminal determines placement stability even when we override the upload protocol.
    pub(crate) survives_history_insertion: bool,
    pub(crate) columns: u16,
    pub(crate) rows: u16,
    pub(crate) pixels: RgbaImage,
    pub(crate) cell_width: u32,
    pub(crate) cell_height: u32,
}

/// Generated output is larger than an image shown as a tool detail.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum PreviewKind {
    Inspected,
    Generated,
    Inline,
}

impl TranscriptImage {
    pub(crate) fn fits(&self, available_columns: u16, cell_size: Option<(u32, u32)>) -> bool {
        self.columns <= available_columns
            && (self.protocol != ImageProtocol::Sixel
                || cell_size == Some((self.cell_width, self.cell_height)))
    }
}

/// Cache the largest useful terminal rendition of a tool result. On a narrow
/// resize, refit its content without the terminal padding or another file read.
pub(crate) struct PreparedImage {
    pub(crate) image: Arc<TranscriptImage>,
    source_size: (u32, u32),
    content_size: (u32, u32),
}

impl PreparedImage {
    pub(crate) fn load_for_cells(
        file: &local::ImageFile,
        columns: u16,
        protocol: ImageProtocol,
        kind: PreviewKind,
        cell_size: Option<(u32, u32)>,
    ) -> Option<Self> {
        if columns == 0 || (protocol == ImageProtocol::Sixel && cell_size.is_none()) {
            return None;
        }
        let source = file.read()?;
        Self::fit_for_cells(&source, columns, protocol, kind, cell_size)
    }

    pub(crate) fn fit_for_cells(
        preview: &Preview,
        columns: u16,
        protocol: ImageProtocol,
        kind: PreviewKind,
        cell_size: Option<(u32, u32)>,
    ) -> Option<Self> {
        if columns == 0 {
            return None;
        }
        // Sixel paints physical pixels. Guessing could paint outside the reserved rows.
        let (cell_width, cell_height) = match protocol {
            ImageProtocol::Sixel => cell_size?,
            ImageProtocol::Kitty | ImageProtocol::KittyLocalFile => match kind {
                PreviewKind::Inspected => (8, 16),
                PreviewKind::Generated | PreviewKind::Inline => cell_size.unwrap_or((8, 16)),
            },
        };
        let (width, height) = preview.size;
        let (columns, max_width, max_height) = match (protocol, kind) {
            (ImageProtocol::Sixel, PreviewKind::Generated | PreviewKind::Inline) => {
                // Fit the original 160 x 80 pixel budget to the source aspect ratio.
                // The encoder scans each six-row band once per active color, so
                // also bound width times band count (including a partial last band).
                const PIXELS: u32 = 160 * 80;
                const BAND_COLUMNS: u32 = 160 * 80_u32.div_ceil(6);
                let height_at_budget =
                    (u64::from(PIXELS) * u64::from(height) / u64::from(width)).isqrt() as u32;
                let height = height_at_budget
                    .clamp(1, 80)
                    .min(height)
                    .min(6 * cell_height);
                let width = (PIXELS / height).min(BAND_COLUMNS / height.div_ceil(6));
                (columns.min(48), width, height)
            }
            (ImageProtocol::Sixel, PreviewKind::Inspected) => {
                (columns.min(48), 160, 80.min(6 * cell_height))
            }
            (_, PreviewKind::Inspected) => (columns.min(48), 384, 6 * cell_height),
            (_, PreviewKind::Generated | PreviewKind::Inline) => {
                let ratio = f64::from(width) / f64::from(height);
                let max_width = if ratio >= 2.0 {
                    768
                } else if ratio >= 1.01 {
                    480
                } else {
                    400
                };
                let max_height = if crate::tui::fullscreen_virtual_image_base().is_some() {
                    6 * cell_height
                } else {
                    400
                };
                (columns, max_width, max_height)
            }
        };
        let max_width = u32::from(columns).saturating_mul(cell_width).min(max_width);
        let max_height = max_height.min(crate::image_decode::MAX_PREVIEW_EDGE);
        let mut pixels = preview.thumbnail(max_width, max_height).into_rgba8();
        let content_size = pixels.dimensions();
        if kind != PreviewKind::Inspected && protocol != ImageProtocol::Sixel {
            pixels = pad_to_cells(pixels, cell_width, cell_height);
        }
        let image = Arc::new(TranscriptImage {
            protocol,
            survives_history_insertion: protocol.survives_history_insertion(),
            columns: pixels.width().div_ceil(cell_width) as u16,
            rows: pixels.height().div_ceil(cell_height) as u16,
            pixels,
            cell_width,
            cell_height,
        });
        Some(Self {
            image,
            content_size,
            source_size: preview.size,
        })
    }

    pub(crate) fn for_columns(
        &self,
        columns: u16,
        kind: PreviewKind,
    ) -> Option<Arc<TranscriptImage>> {
        let image = &self.image;
        if columns >= image.columns {
            return Some(Arc::clone(image));
        }
        let (width, height) = self.content_size;
        let pixels = image::imageops::crop_imm(&image.pixels, 0, 0, width, height).to_image();
        let preview = Preview {
            image: DynamicImage::ImageRgba8(pixels),
            size: self.source_size,
        };
        let cells = Some((image.cell_width, image.cell_height));
        Self::fit_for_cells(&preview, columns, image.protocol, kind, cells).map(|p| p.image)
    }
}

impl TranscriptImage {
    /// Draw only the visible vertical slice, never covering the prompt header or composer.
    pub(crate) fn draw(
        &self,
        writer: &mut impl Write,
        area: Rect,
        first_row: usize,
        placement: KittyPlacement,
    ) -> Result<Option<tempfile::NamedTempFile>> {
        let (top, bottom) = match self.protocol {
            ImageProtocol::Sixel => (
                first_row as u32 * self.cell_height,
                (first_row as u32 + u32::from(area.height)) * self.cell_height,
            ),
            // Kitty scales the entire raster to r=rows; clip at those scaled boundaries.
            ImageProtocol::Kitty | ImageProtocol::KittyLocalFile => (
                first_row as u32 * self.pixels.height() / u32::from(self.rows),
                (first_row as u32 + u32::from(area.height)) * self.pixels.height()
                    / u32::from(self.rows),
            ),
        };
        let top = top.min(self.pixels.height());
        let height = bottom.min(self.pixels.height()) - top;
        if height == 0 {
            return Ok(None);
        }
        let cropped =
            image::imageops::crop_imm(&self.pixels, 0, top, self.pixels.width(), height).to_image();
        let mut file = None;
        // Encoding and temp-file failures must not abort the TUI. Only writes to the actual
        // terminal below are fatal; the existing text entry remains usable without its preview.
        let payload = (|| -> Result<_> {
            Ok(match self.protocol {
                ImageProtocol::Kitty => {
                    let mut png = std::io::Cursor::new(Vec::new());
                    DynamicImage::ImageRgba8(cropped).write_to(&mut png, ImageFormat::Png)?;
                    crate::pets::kitty_transmit_png_bytes(
                        png.get_ref(),
                        self.columns,
                        area.height,
                        placement,
                    )?
                    .into_bytes()
                }
                ImageProtocol::KittyLocalFile => {
                    let mut png = tempfile::Builder::new().suffix(".png").tempfile()?;
                    DynamicImage::ImageRgba8(cropped).write_to(&mut png, ImageFormat::Png)?;
                    png.flush()?;
                    let command = crate::pets::kitty_transmit_png_file_with_id(
                        png.path(),
                        self.columns,
                        area.height,
                        placement,
                    )?;
                    file = Some(png);
                    command.into_bytes()
                }
                ImageProtocol::Sixel => {
                    crate::pets::encode_rgba(cropped.as_raw(), cropped.width(), cropped.height())?
                }
            })
        })();
        let Ok(payload) = payload else {
            return Ok(None);
        };
        queue!(writer, SavePosition)?;
        placement.draw(writer, area, &payload)?;
        queue!(writer, RestorePosition)?;
        Ok(file)
    }
}

/// Kitty stretches a placement to whole cells. Fill the last partial cells
/// with transparency so the fitted pixels keep their scale even when clipped.
fn pad_to_cells(pixels: RgbaImage, cell_width: u32, cell_height: u32) -> RgbaImage {
    let width = pixels.width().next_multiple_of(cell_width);
    let height = pixels.height().next_multiple_of(cell_height);
    // Bound the allocation even for implausible terminal-reported cell sizes.
    if pixels.dimensions() == (width, height) || u64::from(width) * u64::from(height) > 1024 * 1024
    {
        return pixels;
    }
    let mut canvas = RgbaImage::new(width, height);
    image::imageops::replace(&mut canvas, &pixels, /*x*/ 0, /*y*/ 0);
    canvas
}

#[cfg(test)]
#[path = "transcript_image_tests.rs"]
mod tests;
