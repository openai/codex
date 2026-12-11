//! Measures complete PCM and IEEE float frames in a WAV's audio data.

use super::normalized_samples;

/// Measure the frames present, even if the writer overstated the data length.
/// Use the native rate so sub-sample rounding cannot change the duration check.
pub fn wav_duration_seconds(bytes: &[u8]) -> Option<f64> {
    let (frames, rate) = pcm_frames(bytes, FrameSource::Available)?;
    Some(frames as f64 / f64::from(rate))
}

/// Only infer a duration from EOF for a consistent, unknown-length WAV.
pub(super) fn streamed_sample_count(bytes: &[u8]) -> Option<u64> {
    let (frames, rate) = pcm_frames(bytes, FrameSource::Streamed)?;
    Some(normalized_samples(frames, /*numerator*/ 1, rate))
}

enum FrameSource {
    Available,
    Streamed,
}

fn pcm_frames(bytes: &[u8], source: FrameSource) -> Option<(u64, u32)> {
    if bytes.get(..4)? != b"RIFF" || bytes.get(8..12)? != b"WAVE" {
        return None;
    }

    let mut chunks = bytes.get(12..)?;
    let mut format = None;
    while chunks.len() >= 8 {
        let chunk_id = &chunks[..4];
        let size = u32::from_le_bytes(chunks[4..8].try_into().ok()?) as usize;
        let remaining = &chunks[8..];
        // Streaming WAV headers can declare more data than the file contains.
        let chunk = &remaining[..size.min(remaining.len())];
        match chunk_id {
            b"fmt " => {
                let mut encoding = u16::from_le_bytes(chunk.get(..2)?.try_into().ok()?);
                if encoding == 0xfffe {
                    // WAVE_FORMAT_EXTENSIBLE stores the encoding in a subtype GUID.
                    if chunk.get(26..40)?
                        != [0, 0, 0, 0, 0x10, 0, 0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71]
                    {
                        return None;
                    }
                    encoding = u16::from_le_bytes(chunk.get(24..26)?.try_into().ok()?);
                }
                if !matches!(encoding, 1 | 3) {
                    return None;
                }
                let sample_rate = u32::from_le_bytes(chunk.get(4..8)?.try_into().ok()?);
                let block_align = u16::from_le_bytes(chunk.get(12..14)?.try_into().ok()?);
                if sample_rate == 0 || block_align == 0 {
                    return None;
                }
                if matches!(source, FrameSource::Streamed) {
                    let channels = u16::from_le_bytes(chunk[2..4].try_into().ok()?);
                    let byte_rate = u32::from_le_bytes(chunk[8..12].try_into().ok()?);
                    let bits = u16::from_le_bytes(chunk.get(14..16)?.try_into().ok()?);
                    if (encoding == 3 && !matches!(bits, 32 | 64))
                        || channels.checked_mul(bits.div_ceil(8)) != Some(block_align)
                        || sample_rate.checked_mul(u32::from(block_align)) != Some(byte_rate)
                    {
                        return None;
                    }
                }
                format = Some((sample_rate, block_align));
            }
            b"data" => {
                let (sample_rate, block_align) = format?;
                let stride = usize::from(block_align);
                if matches!(source, FrameSource::Streamed) {
                    let riff_size = u32::from_le_bytes(bytes[4..8].try_into().ok()?);
                    if size != u32::MAX as usize
                        || (riff_size != u32::MAX && riff_size as usize != bytes.len() - 8)
                        || chunk.is_empty()
                        || !chunk.len().is_multiple_of(stride)
                    {
                        return None;
                    }
                }
                return Some(((chunk.len() / stride) as u64, sample_rate));
            }
            _ => {}
        }
        chunks = remaining.get(size.checked_add(size % 2)?..)?;
    }
    None
}
