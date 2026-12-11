//! Audio preparation and duration-based token estimates for model inputs.

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use codex_protocol::models::AudioReference;
use codex_protocol::models::ContentItem;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::MAX_PROMPT_AUDIO_INPUT_BYTES;
use codex_protocol::models::ResponseItem;
use codex_utils_cache::BlockingLruCache;
use codex_utils_cache::sha1_digest;
use codex_utils_string::approx_token_count;
use std::io::Cursor;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::OnceLock;
use symphonia::core::codecs::audio::well_known::CODEC_ID_OPUS;
use symphonia::core::formats::FormatOptions;
use symphonia::core::formats::TrackType;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::well_known::FORMAT_ID_ISOMP4;
use symphonia::core::formats::well_known::FORMAT_ID_MKV;
use symphonia::core::formats::well_known::FORMAT_ID_WAVE;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use tracing::warn;

mod mp4;
mod wav;

pub use wav::wav_duration_seconds;

const AUDIO_PROCESSING_ERROR_PLACEHOLDER: &str =
    "audio content omitted because it could not be processed";
const AUDIO_TOO_LARGE_PLACEHOLDER: &str =
    "audio content omitted because it exceeded the supported size limit; use a smaller audio file";
const UNSUPPORTED_AUDIO_FORMAT_PLACEHOLDER: &str =
    "audio content omitted because its format is not supported; use wav, mp3, m4a, webm, or ogg";

const MAX_PROMPT_AUDIO_BASE64_BYTES: usize = MAX_PROMPT_AUDIO_INPUT_BYTES.div_ceil(3) * 4;
// A single request can include dozens of short tool clips. Cache only the digest and duration.
const AUDIO_DURATION_CACHE_SIZE: usize = 128;
const AUDIO_TOKENS_PER_SECOND: u32 = 10;
/// The maximum duration accepted for a single recording by Responses.
pub const MAX_AUDIO_SECONDS: u64 = 20 * 60;
/// Responses hydrates each recording as 24 kHz mono PCM16.
pub const RESPONSES_SAMPLE_RATE: u64 = 24_000;

// Keep the source of the duration so a context estimate cannot change which
// audio survives tool truncation when a rollout is replayed.
#[derive(Clone, Copy)]
enum AudioSamples {
    Probed(u64),
    Recovered(u64),
}

type AudioDurationCache = BlockingLruCache<[u8; 20], Arc<OnceLock<Option<AudioSamples>>>>;

static AUDIO_DURATION_CACHE: LazyLock<AudioDurationCache> = LazyLock::new(|| {
    BlockingLruCache::new(NonZeroUsize::new(AUDIO_DURATION_CACHE_SIZE).unwrap_or(NonZeroUsize::MIN))
});

#[derive(Debug, thiserror::Error)]
pub enum AudioPreparationError {
    #[error("invalid audio data URL: {reason}")]
    InvalidDataUrl { reason: &'static str },
    #[error("unsupported audio format")]
    UnsupportedFormat,
    #[error("audio input is too large ({size} bytes; max {MAX_PROMPT_AUDIO_INPUT_BYTES} bytes)")]
    AudioTooLarge { size: usize },
}

impl AudioPreparationError {
    pub fn placeholder(&self) -> &'static str {
        match self {
            AudioPreparationError::InvalidDataUrl { .. } => AUDIO_PROCESSING_ERROR_PLACEHOLDER,
            AudioPreparationError::UnsupportedFormat => UNSUPPORTED_AUDIO_FORMAT_PLACEHOLDER,
            AudioPreparationError::AudioTooLarge { .. } => AUDIO_TOO_LARGE_PLACEHOLDER,
        }
    }
}

/// Canonicalizes audio inputs and replaces unsupported inputs with text placeholders.
pub fn prepare_response_items(items: &mut [ResponseItem]) {
    for item in items {
        match item {
            ResponseItem::Message { content, .. } => prepare_message_content(content, drop),
            ResponseItem::FunctionCallOutput { output, .. }
            | ResponseItem::CustomToolCallOutput { output, .. } => {
                if let Some(content) = output.content_items_mut() {
                    prepare_tool_output_content(content);
                }
            }
            ResponseItem::AdditionalTools { .. }
            | ResponseItem::Reasoning { .. }
            | ResponseItem::AgentMessage { .. }
            | ResponseItem::LocalShellCall { .. }
            | ResponseItem::FunctionCall { .. }
            | ResponseItem::ToolSearchCall { .. }
            | ResponseItem::CustomToolCall { .. }
            | ResponseItem::ToolSearchOutput { .. }
            | ResponseItem::WebSearchCall { .. }
            | ResponseItem::ImageGenerationCall { .. }
            | ResponseItem::Compaction { .. }
            | ResponseItem::ConfigurationUpdate { .. }
            | ResponseItem::CompactionTrigger { .. }
            | ResponseItem::ContextCompaction { .. }
            | ResponseItem::Other => {}
        }
    }
}

/// Yields validated inline clips in message order, skipping invalid and file-backed parts.
pub fn prepare_message_content(items: &mut [ContentItem], mut retain: impl FnMut(PreparedAudio)) {
    for item in items {
        if let ContentItem::InputAudio {
            audio: AudioReference::Inline { audio_url },
        } = item
        {
            match prepare_inline_audio(audio_url) {
                Ok(audio) => retain(audio),
                Err(error) => {
                    warn!(%error, "failed to prepare message audio");
                    *item = ContentItem::InputText {
                        text: error.placeholder().to_string(),
                    };
                }
            }
        }
    }
}

fn prepare_tool_output_content(items: &mut [FunctionCallOutputContentItem]) {
    for item in items {
        if let FunctionCallOutputContentItem::InputAudio {
            audio: AudioReference::Inline { audio_url },
        } = item
            && let Err(error) = prepare_inline_audio(audio_url)
        {
            warn!(%error, "failed to prepare tool output audio");
            *item = FunctionCallOutputContentItem::InputText {
                text: error.placeholder().to_string(),
            };
        }
    }
}

fn is_data_url(audio_url: &str) -> bool {
    audio_url
        .get(.."data:".len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("data:"))
}

fn canonical_audio_mime(mime: &str) -> Option<&'static str> {
    if mime.eq_ignore_ascii_case("audio/wav")
        || mime.eq_ignore_ascii_case("audio/x-wav")
        || mime.eq_ignore_ascii_case("audio/wave")
        || mime.eq_ignore_ascii_case("audio/vnd.wave")
    {
        Some("audio/wav")
    } else if mime.eq_ignore_ascii_case("audio/mpeg") || mime.eq_ignore_ascii_case("audio/mp3") {
        Some("audio/mpeg")
    } else if mime.eq_ignore_ascii_case("audio/mp4")
        || mime.eq_ignore_ascii_case("audio/m4a")
        || mime.eq_ignore_ascii_case("audio/x-m4a")
    {
        Some("audio/mp4")
    } else if mime.eq_ignore_ascii_case("audio/webm") {
        Some("audio/webm")
    } else if mime.eq_ignore_ascii_case("audio/ogg") {
        Some("audio/ogg")
    } else {
        None
    }
}

/// Budget one file reference at the inline audio rate. Missing or unusable metadata
/// reserves the full 20 minutes accepted by Responses. Admission belongs to Responses.
pub fn estimate_file_audio_tokens(duration: Option<std::time::Duration>) -> usize {
    const MAX_DURATION: std::time::Duration = std::time::Duration::from_secs(MAX_AUDIO_SECONDS);
    let duration = duration
        .filter(|value| !value.is_zero())
        .unwrap_or(MAX_DURATION)
        .min(MAX_DURATION);
    let tokens =
        (duration.as_nanos() * u128::from(AUDIO_TOKENS_PER_SECOND)).div_ceil(1_000_000_000);
    usize::try_from(tokens).unwrap_or(usize::MAX)
}

/// Estimate tool audio on Core's multi-threaded runtime.
pub fn estimate_tool_audio_tokens(audio: &AudioReference) -> usize {
    estimate_tool_audio_tokens_with(audio, estimate_audio_token_count)
}

/// Code Mode can render on a single thread, where blocking cache access is unavailable.
pub fn estimate_tool_audio_tokens_without_cache(audio: &AudioReference) -> usize {
    estimate_tool_audio_tokens_with(audio, estimate_audio_token_count_without_cache)
}

fn estimate_tool_audio_tokens_with(
    audio: &AudioReference,
    inline_cost: impl FnOnce(&str) -> usize,
) -> usize {
    match audio {
        AudioReference::Inline { audio_url } => inline_cost(audio_url),
        AudioReference::File { .. } => estimate_file_audio_tokens(/*duration*/ None),
    }
}

/// Estimate an inline clip already in history. Tool admission and replay must
/// keep using the original probe and encoded-size fallback.
pub fn estimate_inline_audio_context_tokens(audio_url: &str) -> usize {
    match cached_audio_samples(audio_url) {
        Some(AudioSamples::Probed(samples) | AudioSamples::Recovered(samples)) => {
            tokens_for_samples(samples)
        }
        None => {
            approx_token_count(audio_url).min(estimate_file_audio_tokens(/*duration*/ None))
        }
    }
}

/// Estimates audio tokens from decoded duration, falling back to the data URL size.
fn estimate_audio_token_count(audio_url: &str) -> usize {
    token_count_from_samples(audio_url, cached_audio_sample_count(audio_url))
}

/// The same duration-based estimate without accessing the Tokio-dependent cache.
/// Suitable for bounded output rendered on a current-thread runtime.
fn estimate_audio_token_count_without_cache(audio_url: &str) -> usize {
    token_count_from_samples(audio_url, audio_sample_count(audio_url))
}

fn token_count_from_samples(audio_url: &str, samples: Option<u64>) -> usize {
    samples
        .map(tokens_for_samples)
        .unwrap_or_else(|| approx_token_count(audio_url))
}

fn tokens_for_samples(samples: u64) -> usize {
    usize::try_from(samples.div_ceil(RESPONSES_SAMPLE_RATE / u64::from(AUDIO_TOKENS_PER_SECOND)))
        .unwrap_or(usize::MAX)
}

/// Shares the 24 kHz sample estimate used for token estimation on multi-thread runtimes.
pub fn cached_audio_sample_count(audio_url: &str) -> Option<u64> {
    match cached_audio_samples(audio_url) {
        Some(AudioSamples::Probed(samples)) => Some(samples),
        Some(AudioSamples::Recovered(_)) | None => None,
    }
}

fn cached_audio_samples(audio_url: &str) -> Option<AudioSamples> {
    AUDIO_DURATION_CACHE.get_or_init(sha1_digest(audio_url.as_bytes()), || {
        let (mime, bytes) = decode_audio(audio_url).ok()?;
        if let Some(samples) = decoded_sample_count(mime, &bytes) {
            return Some(AudioSamples::Probed(samples));
        }
        if mime == "audio/wav" {
            return short_pcm16_riff_samples(&bytes).map(AudioSamples::Recovered);
        }
        None
    })
}

/// Estimates the number of decoded 24 kHz samples without caching.
pub fn audio_sample_count(audio_url: &str) -> Option<u64> {
    let (mime, bytes) = decode_audio(audio_url).ok()?;
    decoded_sample_count(mime, &bytes)
}

// Round once, after scaling the container time base. A round trip through
// floating-point seconds can add a sample even to an exact 24 kHz input.
fn normalized_samples(ticks: u64, numerator: u32, denominator: u32) -> u64 {
    let scaled = u128::from(ticks) * u128::from(numerator) * u128::from(RESPONSES_SAMPLE_RATE);
    u64::try_from(scaled.div_ceil(u128::from(denominator))).unwrap_or(u64::MAX)
}

// Some PCM16 writers omit the four-byte WAVE tag from the RIFF length.
// Restrict recovery to a canonical header with internally consistent frame
// metadata and exactly the declared data payload. Never infer missing samples.
fn short_pcm16_riff_samples(bytes: &[u8]) -> Option<u64> {
    if bytes.len() <= 44
        || &bytes[..4] != b"RIFF"
        || &bytes[8..16] != b"WAVEfmt "
        || &bytes[36..40] != b"data"
    {
        return None;
    }
    let u16_at = |i: usize| u16::from_le_bytes([bytes[i], bytes[i + 1]]);
    let u32_at =
        |i: usize| u32::from_le_bytes([bytes[i], bytes[i + 1], bytes[i + 2], bytes[i + 3]]);
    let channels = u16_at(22);
    let rate = u32_at(24);
    let stride = u16_at(32);
    let data_len = u32_at(40);
    let size = u32::try_from(bytes.len() - 8).ok()?;
    if u32_at(4) != size - 4
        || u32_at(16) != 16
        || u16_at(20) != 1
        || u16_at(34) != 16
        || channels == 0
        || channels.checked_mul(2) != Some(stride)
        || rate == 0
        || rate.checked_mul(u32::from(stride)) != Some(u32_at(28))
        || data_len != size - 36
        || !data_len.is_multiple_of(u32::from(stride))
    {
        return None;
    }
    let frames = data_len / u32::from(stride);
    Some(normalized_samples(
        u64::from(frames),
        /*numerator*/ 1,
        rate,
    ))
}

fn decoded_sample_count(canonical_mime: &str, bytes: &[u8]) -> Option<u64> {
    let media_source: MediaSourceStream<'_> =
        MediaSourceStream::new(Box::new(Cursor::new(bytes)), Default::default());
    let mut hint = Hint::new();
    hint.mime_type(canonical_mime);
    let mut format = match symphonia::default::get_probe().probe(
        &hint,
        media_source,
        FormatOptions::default(),
        MetadataOptions::default(),
    ) {
        Ok(format) => format,
        Err(error) => {
            tracing::trace!(%error, "failed to read audio duration for token estimation");
            return None;
        }
    };
    let track = format.default_track(TrackType::Audio)?;
    let timing = track.time_base.zip(track.duration).or_else(|| {
        format
            .media_info()
            .time_base
            .zip(format.media_info().duration)
    });
    let declared = timing.map(|(time_base, duration)| {
        normalized_samples(duration.get(), time_base.numer.get(), time_base.denom.get())
    });
    // FFmpeg cannot fill in the lengths when writing a WAV to a pipe.
    if declared.is_none() && format.format_info().format == FORMAT_ID_WAVE {
        return wav::streamed_sample_count(bytes);
    }
    // An incomplete MP4 fragment can look like clean end-of-stream to the
    // demuxer. Check box boundaries and count samples without reading payloads.
    if format.format_info().format == FORMAT_ID_ISOMP4 {
        return mp4::audio_sample_count(bytes, format.as_ref(), declared);
    }
    let codec = track
        .codec_params
        .as_ref()
        .and_then(|params| params.audio());
    if format.format_info().format != FORMAT_ID_MKV
        || codec.is_none_or(|p| p.codec != CODEC_ID_OPUS)
    {
        return declared;
    }
    // Chrome's WebM can omit the duration or advertise only the first cluster.
    if format
        .tracks()
        .iter()
        .filter(|t| t.track_type() == Some(TrackType::Audio))
        .count()
        != 1
    {
        return None;
    }
    let id = track.id;
    let mut samples = 0_u64;
    while let Some(packet) = format.next_packet().ok()? {
        if packet.track_id == id {
            samples = samples.checked_add(opus_packet_samples(&packet.data)?)?;
        }
    }
    (samples > 0)
        .then(|| normalized_samples(samples, /*numerator*/ 1, /*denominator*/ 48_000))
}

/// Sample count at 48 kHz from the Opus TOC (RFC 6716 sections 3.1 and 3.2.5).
fn opus_packet_samples(packet: &[u8]) -> Option<u64> {
    let toc = *packet.first()?;
    let config = usize::from(toc >> 3);
    let samples_per_frame = match config {
        0..=11 => [480, 960, 1920, 2880][config % 4],
        12..=15 => [480, 960][config % 2],
        _ => [120, 240, 480, 960][config % 4],
    };
    let frames = match toc & 3 {
        0 => 1,
        1 | 2 => 2,
        _ => u64::from(packet.get(1)? & 0x3f),
    };
    let samples = frames * samples_per_frame;
    (1..=5760).contains(&samples).then_some(samples)
}

/// A validated recording. Reuse the decoded bytes for measurement and transcription.
pub struct PreparedAudio {
    pub mime: &'static str,
    pub bytes: Vec<u8>,
}

impl PreparedAudio {
    pub fn token_count(&self, audio_url: &str) -> usize {
        token_count_from_samples(audio_url, decoded_sample_count(self.mime, &self.bytes))
    }
}

pub fn prepare_inline_audio(
    audio_url: &mut String,
) -> Result<PreparedAudio, AudioPreparationError> {
    let (mime, bytes) = decode_audio(audio_url)?;
    normalize_validated_header(audio_url, mime);
    Ok(PreparedAudio { mime, bytes })
}

// The standard base64 decoder has already validated the payload, including padding.
fn normalize_validated_header(url: &mut String, mime: &str) {
    let canonical = format!("data:{mime};base64");
    if let Some((header, _)) = url.split_once(',')
        && header != canonical
    {
        url.replace_range(..header.len(), &canonical);
    }
}

/// Canonical inline representation for a validated payload.
pub fn audio_data_url(mime: &str, data: &[u8]) -> String {
    let mut url =
        String::with_capacity("data:;base64,".len() + mime.len() + data.len().div_ceil(3) * 4);
    url.push_str("data:");
    url.push_str(mime);
    url.push_str(";base64,");
    BASE64_STANDARD.encode_string(data, &mut url);
    url
}

/// Parses a size-bounded audio data URL. A file-writing host also verifies its media container.
pub fn decode_audio(audio_url: &str) -> Result<(&'static str, Vec<u8>), AudioPreparationError> {
    if !is_data_url(audio_url) {
        return Err(AudioPreparationError::InvalidDataUrl {
            reason: "audio input must be a data URL",
        });
    }

    let (metadata, payload) =
        audio_url
            .split_once(',')
            .ok_or(AudioPreparationError::InvalidDataUrl {
                reason: "missing payload separator",
            })?;
    let metadata = metadata
        .get("data:".len()..)
        .ok_or(AudioPreparationError::InvalidDataUrl {
            reason: "missing data URL prefix",
        })?;
    let mut metadata_parts = metadata.split(';');
    let mime = metadata_parts
        .next()
        .filter(|mime| !mime.is_empty())
        .ok_or(AudioPreparationError::InvalidDataUrl {
            reason: "missing media type",
        })?;
    let canonical_mime =
        canonical_audio_mime(mime).ok_or(AudioPreparationError::UnsupportedFormat)?;
    if !metadata_parts.any(|part| part.eq_ignore_ascii_case("base64")) {
        return Err(AudioPreparationError::InvalidDataUrl {
            reason: "audio payload is not base64 encoded",
        });
    }
    if payload.len() > MAX_PROMPT_AUDIO_BASE64_BYTES {
        return Err(AudioPreparationError::AudioTooLarge {
            size: payload.len(),
        });
    }

    let bytes =
        BASE64_STANDARD
            .decode(payload)
            .map_err(|_| AudioPreparationError::InvalidDataUrl {
                reason: "invalid base64 payload",
            })?;
    if bytes.is_empty() {
        return Err(AudioPreparationError::InvalidDataUrl {
            reason: "audio payload is empty",
        });
    }
    if bytes.len() > MAX_PROMPT_AUDIO_INPUT_BYTES {
        return Err(AudioPreparationError::AudioTooLarge { size: bytes.len() });
    }

    Ok((canonical_mime, bytes))
}

#[cfg(test)]
#[path = "audio_preparation_tests.rs"]
mod tests;
