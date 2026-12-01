//! Decode image pixels in their display orientation within the caller's allocation limits.

mod jpeg;

#[cfg(test)]
pub(crate) use jpeg::decode_scaled as scaled_jpeg;

use image::DynamicImage;
use image::ImageDecoder;
use image::ImageError;
use image::ImageFormat;
use image::ImageReader;
use image::ImageResult;
use image::Limits;
use image::error::LimitErrorKind;
use std::io::BufRead;
use std::io::Cursor;
use std::io::Seek;

// The thumbnail can be smaller than the oriented source used for labels and layout.
pub(crate) struct Preview {
    pub(crate) image: DynamicImage,
    pub(crate) size: (u32, u32),
}

pub(crate) const MAX_PREVIEW_EDGE: u32 = 768;

impl Preview {
    /// Fit against the original aspect ratio, including when the decoder rounded
    /// each axis up to a whole JPEG block.
    pub(crate) fn thumbnail(&self, max_width: u32, max_height: u32) -> DynamicImage {
        let (width, height) = self.size;
        if self.size == (self.image.width(), self.image.height()) {
            return self
                .image
                .thumbnail(max_width.min(width), max_height.min(height));
        }
        // Bound interpolation even if the terminal reports very large cells.
        let scale = (f64::from(max_width.min(MAX_PREVIEW_EDGE)) / f64::from(width))
            .min(f64::from(max_height.min(MAX_PREVIEW_EDGE)) / f64::from(height))
            .min(1.0);
        let fit = |axis: u32| (f64::from(axis) * scale).round().max(1.0) as u32;
        self.image.thumbnail_exact(fit(width), fit(height))
    }
}

/// Retry oversized JPEGs at one sample per block using the same encoded bytes.
pub(crate) fn decode_preview(bytes: &[u8], format: ImageFormat) -> ImageResult<Preview> {
    let mut limits = Limits::default();
    limits.max_alloc = Some(32 * 1024 * 1024);
    let reader = ImageReader::with_format(Cursor::new(bytes), format);
    match decode_oriented(reader, limits.clone()) {
        Ok(image) => {
            let size = (image.width(), image.height());
            Ok(Preview { image, size })
        }
        Err(ImageError::Limits(error))
            if format == ImageFormat::Jpeg
                && error.kind() == LimitErrorKind::InsufficientMemory =>
        {
            jpeg::decode_scaled(bytes, limits).ok_or(ImageError::Limits(error))
        }
        Err(error) => Err(error),
    }
}

pub(crate) fn decode_oriented(
    mut reader: ImageReader<impl BufRead + Seek>,
    mut limits: Limits,
) -> ImageResult<DynamicImage> {
    reader.limits(limits.clone());
    let mut decoder = reader.into_decoder()?;
    // Match ImageReader::decode's allocation check before allocating the pixel buffer.
    limits.reserve(decoder.total_bytes())?;
    decoder.set_limits(limits)?;

    let orientation = decoder.orientation().ok();
    let mut image = DynamicImage::from_decoder(decoder)?;
    if let Some(orientation) = orientation {
        image.apply_orientation(orientation);
    }
    Ok(image)
}

#[cfg(test)]
#[path = "image_decode_tests.rs"]
mod tests;
