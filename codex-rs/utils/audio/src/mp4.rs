//! Measure decoded AAC in fragmented MP4s, whose initial track duration can be zero
//! or cover only the first fragment. Each MP4 audio sample is one AAC access unit.

use symphonia::core::codecs::audio::well_known::CODEC_ID_AAC;
use symphonia::core::formats::FormatReader;
use symphonia::core::formats::TrackType;
use symphonia_common::mpeg::audio::AudioObjectType;
use symphonia_common::mpeg::audio::AudioSpecificConfig;

pub(super) fn audio_sample_count(
    mut bytes: &[u8],
    format: &dyn FormatReader,
    declared: Option<u64>,
) -> Option<u64> {
    let track = format.default_track(TrackType::Audio)?;
    let codec = track.codec_params.as_ref()?.audio()?;
    if codec.codec != CODEC_ID_AAC {
        return declared;
    }

    let mut movie = None;
    let mut fragments: Option<u64> = None;
    let mut needs_media = false;
    let mut media_bytes = 0_u64;
    while !bytes.is_empty() {
        let (kind, data) = next_box(&mut bytes)?;
        match kind {
            b"moov" if movie.is_none() => movie = Some(data),
            b"moov" => return None, // A second initialization can change the codec configuration.
            b"moof" => {
                if needs_media {
                    return None;
                }
                let count = fragments.get_or_insert(0);
                *count = count.checked_add(fragment_samples(data, track.id)?)?;
                needs_media = true;
            }
            b"mdat" => {
                media_bytes += data.len() as u64;
                needs_media = false;
            }
            _ => {}
        }
    }
    let Some(fragment_samples) = fragments else {
        return declared;
    };
    let samples = initial_samples(movie?, track.id)?.checked_add(fragment_samples)?;
    if needs_media || samples == 0 || samples > media_bytes {
        return None;
    }
    // The downstream decoder can select a different stream in a multi-audio file.
    if format
        .tracks()
        .iter()
        .filter(|track| track.track_type() == Some(TrackType::Audio))
        .count()
        != 1
    {
        return None;
    }
    let config = AudioSpecificConfig::read(codec.extra_data.as_deref()?).ok()?;
    if config.sample_rate == 0 || config.samples == 0 {
        return None;
    }
    if !matches!(
        config.object_type,
        AudioObjectType::Main | AudioObjectType::Lc | AudioObjectType::Ssr
    ) {
        return None;
    }
    Some(super::normalized_samples(
        samples.checked_mul(config.samples as u64)?,
        /*numerator*/ 1,
        config.sample_rate,
    ))
}

fn fragment_samples(mut bytes: &[u8], track_id: u32) -> Option<u64> {
    const TRACK_RUN: &[u8; 4] = b"trun"; // codespell:ignore trun

    let mut samples = 0_u64;
    while !bytes.is_empty() {
        let (kind, mut track) = next_box(&mut bytes)?;
        if kind != b"traf" {
            continue;
        }
        let header = find_box(track, *b"tfhd")?;
        if read_u32(header.get(4..)?)? != track_id {
            continue;
        }
        while !track.is_empty() {
            let (kind, run) = next_box(&mut track)?;
            if kind == TRACK_RUN {
                samples = samples.checked_add(u64::from(read_u32(run.get(4..)?)?))?;
            }
        }
    }
    Some(samples)
}

fn initial_samples(mut movie: &[u8], track_id: u32) -> Option<u64> {
    while !movie.is_empty() {
        let (kind, track) = next_box(&mut movie)?;
        if kind != b"trak" {
            continue;
        }
        let header = find_box(track, *b"tkhd")?;
        let id_offset = match header.first()? {
            0 => 12,
            1 => 20,
            _ => return None,
        };
        if read_u32(header.get(id_offset..)?)? != track_id {
            continue;
        }
        let mut table = track;
        for kind in [*b"mdia", *b"minf", *b"stbl"] {
            table = find_box(table, kind)?;
        }
        // Multiple sample descriptions may specify different rates or frame lengths.
        if read_u32(find_box(table, *b"stsd")?.get(4..)?)? != 1 {
            return None;
        }
        let sizes = find_box(table, *b"stsz").or_else(|| find_box(table, *b"stz2"))?;
        return Some(u64::from(read_u32(sizes.get(8..)?)?));
    }
    None
}

fn read_u32(bytes: &[u8]) -> Option<u32> {
    Some(u32::from_be_bytes(*bytes.first_chunk()?))
}

fn find_box(mut bytes: &[u8], kind: [u8; 4]) -> Option<&[u8]> {
    while !bytes.is_empty() {
        let (name, data) = next_box(&mut bytes)?;
        if *name == kind {
            return Some(data);
        }
    }
    None
}

// Skip media payloads by their declared box sizes. Never iterate or allocate based
// on a sample count from the file. A partial header or payload invalidates the scan.
fn next_box<'a>(bytes: &mut &'a [u8]) -> Option<(&'a [u8; 4], &'a [u8])> {
    let size = read_u32(bytes)?;
    let kind = bytes.get(4..)?.first_chunk()?;
    let (size, header) = match size {
        0 => (bytes.len(), 8),
        1 => (
            usize::try_from(u64::from_be_bytes(*bytes.get(8..)?.first_chunk()?)).ok()?,
            16,
        ),
        size => (size as usize, 8),
    };
    let data = bytes.split_off(..size)?.get(header..)?;
    Some((kind, data))
}
