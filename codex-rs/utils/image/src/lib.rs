use std::io::Cursor;
use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Weak;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use codex_utils_cache::BlockingLruCache;
use image::ColorType;
use image::DynamicImage;
use image::GenericImageView;
use image::ImageDecoder;
use image::ImageEncoder;
use image::ImageFormat;
use image::ImageReader;
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::PngEncoder;
use image::codecs::webp::WebPEncoder;
use image::imageops::FilterType;
use image::metadata::Orientation;

const IMAGE_HEADER_BYTES: usize = 96 * 1024;
const DATA_URL_PREFIX: &str = "data:";
pub const PROMPT_IMAGE_PATCH_SIZE: u32 = 32;
/// Maximum width or height used when resizing images before uploading.
pub const MAX_DIMENSION: u32 = 2048;
/// Maximum accepted byte length for prompt image input representations.
///
/// This is a high sanity guard against pathological inputs, not a protocol
/// requirement or target upload size.
pub const MAX_PROMPT_IMAGE_INPUT_BYTES: usize = 1024 * 1024 * 1024;
/// Use the same byte limit for input and output so a saved image fits on replay.
/// At the pixel limit, 16-bit RGBA uses 81,920,000 bytes. Round up for PNG overhead.
pub const MAX_SANITIZED_IMAGE_BYTES: usize = 79 * 1024 * 1024;
const MAX_IMAGE_CACHE_BYTES: usize = 64 * 1024 * 1024;

pub mod error;
mod sanitizer;

pub use crate::error::ImageProcessingError;

#[derive(Debug, Clone)]
pub struct EncodedImage {
    pub bytes: Arc<Vec<u8>>,
    pub mime: String,
    pub source_width: u32,
    pub source_height: u32,
    pub width: u32,
    pub height: u32,
    /// Set by the sanitizer only. Legacy encodes and unchanged sources have no claim.
    pub sanitized_color: Option<image::ColorType>,
}

impl EncodedImage {
    pub fn into_data_url(self) -> String {
        data_url_from_bytes(&self.mime, &self.bytes)
    }
}

/// Wraps image bytes in a data URL without decoding or validating them.
pub fn data_url_from_bytes(mime: &str, bytes: &[u8]) -> String {
    // Deferred inputs may still be large. Encode directly into the URL buffer.
    let mut url = format!("data:{mime};base64,");
    if let Some(encoded_len) = base64::encoded_len(bytes.len(), /*padding*/ true) {
        url.reserve_exact(encoded_len);
    }
    BASE64_STANDARD.encode_string(bytes, &mut url);
    url
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PromptImageMode {
    ResizeToFit,
    Original,
    ResizeWithLimits(PromptImageResizeLimits),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum PromptImageDecoder {
    #[default]
    Legacy,
    Sanitizer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PromptImageResizeLimits {
    pub max_dimension: u32,
    pub max_patches: usize,
}

impl PromptImageMode {
    /// Resize policy for high-detail prompt images.
    pub const HIGH_DETAIL: Self = Self::ResizeWithLimits(PromptImageResizeLimits {
        max_dimension: 2048,
        max_patches: 2_500,
    });
    /// Resize policy for original-detail prompt images.
    pub const ORIGINAL_DETAIL: Self = Self::ResizeWithLimits(PromptImageResizeLimits {
        max_dimension: 6000,
        max_patches: 10_000,
    });
}

struct ImageMetadata {
    icc_profile: Option<Vec<u8>>,
    exif: Option<Vec<u8>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct ImageCacheKey {
    // A hit can authorize reusing the supplied bytes, so the key must resist collisions.
    digest: blake3::Hash,
    mode: PromptImageMode,
    decoder: PromptImageDecoder,
}

/// A source entry records a successful pixel decode that needed no resizing or re-encoding.
/// Other results, including sanitized images, always retain the decoder's output.
#[derive(Clone)]
enum PreparedImage {
    Source {
        // The Vec's buffer is separate from the Arc allocation kept alive by this Weak.
        bytes: Weak<Vec<u8>>,
        format: ImageFormat,
        width: u32,
        height: u32,
        encoded_len: usize,
    },
    Encoded(EncodedImage),
}

impl PreparedImage {
    /// Count the full allocation for retained buffers. Source entries keep their
    /// original encoded length for eviction even after the last caller drops the bytes.
    fn cache_cost_bytes(&self) -> usize {
        match self {
            Self::Source { encoded_len, .. } => *encoded_len,
            Self::Encoded(image) => image.bytes.capacity(),
        }
    }

    /// Take the matching input buffer only if no caller still owns the source bytes.
    /// Leave unused input with the caller so it can be freed outside the cache lock.
    fn resolve(&mut self, source: &mut Vec<u8>) -> EncodedImage {
        match self {
            Self::Source {
                bytes,
                format,
                width,
                height,
                ..
            } => EncodedImage {
                bytes: bytes.upgrade().unwrap_or_else(|| {
                    let shared = Arc::new(std::mem::take(source));
                    *bytes = Arc::downgrade(&shared);
                    shared
                }),
                mime: format_to_mime(*format),
                source_width: *width,
                source_height: *height,
                width: *width,
                height: *height,
                sanitized_color: None,
            },
            Self::Encoded(image) => image.clone(),
        }
    }
}

type ImageCache = BlockingLruCache<ImageCacheKey, PreparedImage>;

static IMAGE_CACHE: LazyLock<ImageCache> =
    LazyLock::new(|| BlockingLruCache::new(NonZeroUsize::new(32).unwrap_or(NonZeroUsize::MIN)));

pub fn load_for_prompt_bytes(
    path: &Path,
    file_bytes: Vec<u8>,
    mode: PromptImageMode,
) -> Result<EncodedImage, ImageProcessingError> {
    load_for_prompt_bytes_with_decoder(path, file_bytes, mode, PromptImageDecoder::Legacy)
}

fn load_for_prompt_bytes_with_decoder(
    path: &Path,
    mut file_bytes: Vec<u8>,
    mode: PromptImageMode,
    decoder: PromptImageDecoder,
) -> Result<EncodedImage, ImageProcessingError> {
    let key = ImageCacheKey {
        digest: blake3::hash(&file_bytes),
        mode,
        decoder,
    };

    if let Some(image) = IMAGE_CACHE.with_mut(|cache| {
        cache
            .get_mut(&key)
            .map(|entry| entry.resolve(&mut file_bytes))
    }) {
        return Ok(image);
    }

    let image = prepare_for_prompt(path, &file_bytes, mode, decoder)?;
    Ok(cache_image(
        &IMAGE_CACHE,
        key,
        image,
        file_bytes,
        MAX_IMAGE_CACHE_BYTES,
    ))
}

/// Validate the pixels before deciding whether the caller can reuse the source bytes.
fn prepare_for_prompt(
    path: &Path,
    file_bytes: &[u8],
    mode: PromptImageMode,
    decoder: PromptImageDecoder,
) -> Result<PreparedImage, ImageProcessingError> {
    if decoder == PromptImageDecoder::Sanitizer {
        return sanitizer::sanitize(path, file_bytes, mode).map(PreparedImage::Encoded);
    }
    let guessed_format = image::guess_format(file_bytes)
        .map_err(|source| ImageProcessingError::decode_error(path, source))?;
    let mut decoder = ImageReader::with_format(Cursor::new(file_bytes), guessed_format)
        .into_decoder()
        .map_err(|source| ImageProcessingError::decode_error(path, source))?;
    // Preserve the metadata most important for rendering prompt images faithfully: the color
    // profile and EXIF data, including orientation. Other format-specific metadata is
    // intentionally not copied.
    let metadata = ImageMetadata {
        // Only RGB profiles are safe across every re-encoding path. For example, JPEG decoding
        // can convert CMYK/YCCK pixels to RGB while retaining the source profile; copying it
        // would mislabel the output. Bytes 16..20 are the ICC data color space signature.
        icc_profile: decoder
            .icc_profile()
            .ok()
            .flatten()
            .filter(|profile| profile.get(16..20) == Some(b"RGB ")),
        exif: decoder.exif_metadata().ok().flatten(),
    };
    let dynamic = DynamicImage::from_decoder(decoder)
        .map_err(|source| ImageProcessingError::decode_error(path, source))?;

    let (width, height) = dynamic.dimensions();

    let resized = resize_for_prompt(&dynamic, mode);
    let target_format = if can_preserve_source_bytes(guessed_format) {
        if resized.is_none() {
            return Ok(PreparedImage::Source {
                bytes: Weak::new(),
                format: guessed_format,
                width,
                height,
                encoded_len: file_bytes.len(),
            });
        }
        guessed_format
    } else {
        ImageFormat::Png
    };
    let output = resized.as_ref().unwrap_or(&dynamic);
    let (bytes, output_format) = encode_image(output, target_format, metadata)?;
    Ok(PreparedImage::Encoded(EncodedImage {
        bytes: Arc::new(bytes),
        mime: format_to_mime(output_format),
        source_width: width,
        source_height: height,
        width: output.width(),
        height: output.height(),
        sanitized_color: None,
    }))
}

fn cache_image(
    cache: &ImageCache,
    key: ImageCacheKey,
    mut entry: PreparedImage,
    mut source: Vec<u8>,
    byte_capacity: usize,
) -> EncodedImage {
    if entry.cache_cost_bytes() > byte_capacity {
        return entry.resolve(&mut source);
    }

    cache.with_mut(|cache| {
        // Another caller may have inserted the same image while we decoded it.
        if let Some(existing) = cache.get_mut(&key) {
            return existing.resolve(&mut source);
        }
        let image = entry.resolve(&mut source);
        cache.put(key, entry);
        let mut cached_bytes = cache
            .iter()
            .map(|(_, image)| image.cache_cost_bytes())
            .sum::<usize>();
        while cached_bytes > byte_capacity {
            let Some((_, evicted)) = cache.pop_lru() else {
                break;
            };
            cached_bytes -= evicted.cache_cost_bytes();
        }
        image
    })
}

pub fn load_data_url_for_prompt(
    image_url: &str,
    mode: PromptImageMode,
    decoder: PromptImageDecoder,
) -> Result<EncodedImage, ImageProcessingError> {
    let bytes = decode_data_url(image_url, decoder)?;
    load_for_prompt_bytes_with_decoder(Path::new("<data-url-image>"), bytes, mode, decoder)
}

pub fn load_data_url_for_prompt_uncached(
    image_url: &str,
    mode: PromptImageMode,
    decoder: PromptImageDecoder,
) -> Result<EncodedImage, ImageProcessingError> {
    let mut bytes = decode_data_url(image_url, decoder)?;
    Ok(
        prepare_for_prompt(Path::new("<data-url-image>"), &bytes, mode, decoder)?
            .resolve(&mut bytes),
    )
}

/// Reads display dimensions from at most a header's worth of base64, without decoding pixels.
pub fn encoded_dimensions(encoded: &str) -> Option<[u32; 2]> {
    let prefix = &encoded.as_bytes()[..encoded.len().min(IMAGE_HEADER_BYTES / 3 * 4)];
    image_dimensions(&BASE64_STANDARD.decode(prefix).ok()?)
}

/// Reads display dimensions from the same bounded header for already decoded image bytes.
pub fn image_dimensions(bytes: &[u8]) -> Option<[u32; 2]> {
    let header = &bytes[..bytes.len().min(IMAGE_HEADER_BYTES)];
    let mut decoder = ImageReader::new(Cursor::new(header))
        .with_guessed_format()
        .ok()?
        .into_decoder()
        .ok()?;
    let (width, height) = decoder.dimensions();
    if width == 0 || height == 0 {
        return None;
    }
    Some(match decoder.orientation().ok()? {
        Orientation::Rotate90
        | Orientation::Rotate270
        | Orientation::Rotate90FlipH
        | Orientation::Rotate270FlipH => [height, width],
        _ => [width, height],
    })
}

/// Borrows the payload of a base64 image data URL without validating or decoding it.
pub fn parse_base64_image_data_url(url: &str) -> Option<&str> {
    let (metadata, payload) = parse_base64_data_url(url).ok()?;
    metadata
        .get(.."image/".len())?
        .eq_ignore_ascii_case("image/")
        .then_some(payload)
}

fn parse_base64_data_url(url: &str) -> Result<(&str, &str), &'static str> {
    let (_, rest) = url
        .split_at_checked(DATA_URL_PREFIX.len())
        .filter(|(prefix, _)| prefix.eq_ignore_ascii_case(DATA_URL_PREFIX))
        .ok_or("missing data: prefix")?;
    let (metadata, payload) = rest.split_once(',').ok_or("missing comma separator")?;
    if !metadata
        .split(';')
        .any(|part| part.eq_ignore_ascii_case("base64"))
    {
        return Err("only base64 data URLs are supported");
    }
    Ok((metadata, payload))
}

fn decode_data_url(
    image_url: &str,
    decoder: PromptImageDecoder,
) -> Result<Vec<u8>, ImageProcessingError> {
    let (_, encoded) = parse_base64_data_url(image_url).map_err(|reason| {
        ImageProcessingError::InvalidDataUrl {
            reason: reason.to_string(),
        }
    })?;
    let (max_bytes, max_base64_bytes) = match decoder {
        PromptImageDecoder::Legacy => (MAX_PROMPT_IMAGE_INPUT_BYTES, MAX_PROMPT_IMAGE_INPUT_BYTES),
        PromptImageDecoder::Sanitizer => (
            MAX_SANITIZED_IMAGE_BYTES,
            MAX_SANITIZED_IMAGE_BYTES.div_ceil(3) * 4,
        ),
    };
    if encoded.len() > max_base64_bytes {
        return Err(ImageProcessingError::ImageTooLarge {
            representation: "base64 payload",
            size: encoded.len(),
            max: max_base64_bytes,
        });
    }
    let file_bytes =
        BASE64_STANDARD
            .decode(encoded)
            .map_err(|source| ImageProcessingError::InvalidDataUrl {
                reason: format!("invalid base64 payload: {source}"),
            })?;
    if file_bytes.len() > max_bytes {
        return Err(ImageProcessingError::ImageTooLarge {
            representation: "decoded input",
            size: file_bytes.len(),
            max: max_bytes,
        });
    }

    Ok(file_bytes)
}

fn resize_for_prompt(image: &DynamicImage, mode: PromptImageMode) -> Option<DynamicImage> {
    let (width, height) = image.dimensions();
    match mode {
        PromptImageMode::ResizeToFit if width > MAX_DIMENSION || height > MAX_DIMENSION => {
            Some(image.resize(MAX_DIMENSION, MAX_DIMENSION, FilterType::Triangle))
        }
        PromptImageMode::ResizeWithLimits(limits) => {
            let (target_width, target_height) =
                prompt_image_output_dimensions_for_limits(width, height, limits);
            if (target_width, target_height) == (width, height) {
                return None;
            }
            Some(image.resize_exact(target_width, target_height, FilterType::Triangle))
        }
        PromptImageMode::ResizeToFit | PromptImageMode::Original => None,
    }
}

fn prompt_image_output_dimensions_for_limits(
    width: u32,
    height: u32,
    limits: PromptImageResizeLimits,
) -> (u32, u32) {
    let width = width.max(1);
    let height = height.max(1);
    if prompt_image_dimensions_fit(width, height, limits) {
        return (width, height);
    }

    let max_dimension_scale =
        (f64::from(limits.max_dimension) / f64::from(width.max(height))).min(1.0);
    let width = ((f64::from(width) * max_dimension_scale).round() as u32).max(1);
    let height = ((f64::from(height) * max_dimension_scale).round() as u32).max(1);
    if prompt_image_dimensions_fit(width, height, limits) {
        return (width, height);
    }

    let width_f64 = f64::from(width);
    let height_f64 = f64::from(height);
    let patch_size = f64::from(PROMPT_IMAGE_PATCH_SIZE);
    let mut scale =
        (patch_size * patch_size * limits.max_patches as f64 / width_f64 / height_f64).sqrt();
    // Match Responses patch-budget math: shrink by area, then round the scaled
    // patch grid down so integer output dimensions remain within the budget.
    let scaled_patches_wide = width_f64 * scale / patch_size;
    let scaled_patches_high = height_f64 * scale / patch_size;
    scale *= (scaled_patches_wide.floor() / scaled_patches_wide)
        .min(scaled_patches_high.floor() / scaled_patches_high);

    (
        ((width_f64 * scale).floor() as u32).max(1),
        ((height_f64 * scale).floor() as u32).max(1),
    )
}

fn prompt_image_dimensions_fit(width: u32, height: u32, limits: PromptImageResizeLimits) -> bool {
    let patches_wide = width.div_ceil(PROMPT_IMAGE_PATCH_SIZE);
    let patches_high = height.div_ceil(PROMPT_IMAGE_PATCH_SIZE);
    let patch_count = u64::from(patches_wide) * u64::from(patches_high);
    width <= limits.max_dimension
        && height <= limits.max_dimension
        && patch_count <= limits.max_patches as u64
}

fn can_preserve_source_bytes(format: ImageFormat) -> bool {
    // Public API docs explicitly call out non-animated GIF support only.
    // Preserve byte-for-byte only for formats we can safely pass through.
    matches!(
        format,
        ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::WebP
    )
}

fn encode_image(
    image: &DynamicImage,
    preferred_format: ImageFormat,
    metadata: ImageMetadata,
) -> Result<(Vec<u8>, ImageFormat), ImageProcessingError> {
    let target_format = match preferred_format {
        ImageFormat::Jpeg => ImageFormat::Jpeg,
        ImageFormat::WebP => ImageFormat::WebP,
        _ => ImageFormat::Png,
    };

    let mut buffer = Vec::new();
    let ImageMetadata { icc_profile, exif } = metadata;

    match target_format {
        ImageFormat::Png => {
            let rgba = image.to_rgba8();
            let mut encoder = PngEncoder::new(&mut buffer);
            apply_image_metadata(&mut encoder, icc_profile, exif, target_format)?;
            encoder
                .write_image(
                    rgba.as_raw(),
                    image.width(),
                    image.height(),
                    ColorType::Rgba8.into(),
                )
                .map_err(|source| ImageProcessingError::Encode {
                    format: target_format,
                    source,
                })?;
        }
        ImageFormat::Jpeg => {
            let mut encoder = JpegEncoder::new_with_quality(&mut buffer, 85);
            apply_image_metadata(&mut encoder, icc_profile, exif, target_format)?;
            encoder
                .encode_image(image)
                .map_err(|source| ImageProcessingError::Encode {
                    format: target_format,
                    source,
                })?;
        }
        ImageFormat::WebP => {
            let rgba = image.to_rgba8();
            let mut encoder = WebPEncoder::new_lossless(&mut buffer);
            apply_image_metadata(&mut encoder, icc_profile, exif, target_format)?;
            encoder
                .write_image(
                    rgba.as_raw(),
                    image.width(),
                    image.height(),
                    ColorType::Rgba8.into(),
                )
                .map_err(|source| ImageProcessingError::Encode {
                    format: target_format,
                    source,
                })?;
        }
        _ => unreachable!("unsupported target_format should have been handled earlier"),
    }

    Ok((buffer, target_format))
}

fn apply_image_metadata(
    encoder: &mut impl ImageEncoder,
    icc_profile: Option<Vec<u8>>,
    exif: Option<Vec<u8>>,
    format: ImageFormat,
) -> Result<(), ImageProcessingError> {
    if let Some(icc_profile) = icc_profile {
        encoder
            .set_icc_profile(icc_profile)
            .map_err(|source| ImageProcessingError::Encode {
                format,
                source: image::ImageError::Unsupported(source),
            })?;
    }
    if let Some(exif) = exif {
        encoder
            .set_exif_metadata(exif)
            .map_err(|source| ImageProcessingError::Encode {
                format,
                source: image::ImageError::Unsupported(source),
            })?;
    }
    Ok(())
}

fn format_to_mime(format: ImageFormat) -> String {
    match format {
        ImageFormat::Jpeg => "image/jpeg".to_string(),
        ImageFormat::Gif => "image/gif".to_string(),
        ImageFormat::WebP => "image/webp".to_string(),
        _ => "image/png".to_string(),
    }
}

#[cfg(test)]
#[path = "image_tests.rs"]
mod tests;
