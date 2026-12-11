use codex_protocol::models::AudioReference;
use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::FunctionCallOutputPayload;
use pretty_assertions::assert_eq;

use super::*;

#[test]
fn normalized_samples_preserve_the_exact_combined_pcm_limit() {
    let first = normalized_samples(
        /*ticks*/ 8_000_005, /*numerator*/ 1, /*denominator*/ 24_000,
    );
    let second = normalized_samples(
        /*ticks*/ 25_554_427, /*numerator*/ 1, /*denominator*/ 24_000,
    );
    assert_eq!((first + second) * 2, 64 * 1024 * 1024);
    assert_eq!(
        normalized_samples(
            /*ticks*/ 3, /*numerator*/ 1, /*denominator*/ 48_000
        ),
        2
    );
    assert_eq!(
        normalized_samples(u64::MAX, u32::MAX, /*denominator*/ 1),
        u64::MAX
    );
}

#[test]
fn preparation_canonicalizes_data_urls_and_rejects_remote_urls() {
    let mut items = vec![ResponseItem::Message {
        status: None,
        encrypted_content: None,
        id: None,
        role: "user".to_string(),
        content: vec![
            ContentItem::InputAudio {
                audio: AudioReference::File {
                    file_id: "file_audio".into(),
                },
            },
            ContentItem::InputAudio {
                audio: AudioReference::Inline {
                    audio_url: "data:audio/x-wav;base64,YXVkaW8=".to_string(),
                },
            },
            ContentItem::InputAudio {
                audio: AudioReference::Inline {
                    audio_url: "data:audio/ogg;base64,YXVkaW8=".to_string(),
                },
            },
            ContentItem::InputAudio {
                audio: AudioReference::Inline {
                    audio_url: "https://example.com/audio.mp3".to_string(),
                },
            },
        ],
        phase: None,
        internal_chat_message_metadata_passthrough: None,
    }];

    prepare_response_items(&mut items);

    assert_eq!(
        items,
        vec![ResponseItem::Message {
            encrypted_content: None,
            status: None,
            id: None,
            role: "user".to_string(),
            content: vec![
                ContentItem::InputAudio {
                    audio: AudioReference::File {
                        file_id: "file_audio".into(),
                    }
                },
                ContentItem::InputAudio {
                    audio: AudioReference::Inline {
                        audio_url: "data:audio/wav;base64,YXVkaW8=".to_string()
                    }
                },
                ContentItem::InputAudio {
                    audio: AudioReference::Inline {
                        audio_url: "data:audio/ogg;base64,YXVkaW8=".to_string()
                    }
                },
                ContentItem::InputText {
                    text: "audio content omitted because it could not be processed".to_string(),
                },
            ],
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        }]
    );
}

#[test]
fn preparation_replaces_invalid_message_audio_with_placeholders() {
    let mut items = vec![ResponseItem::Message {
        status: None,
        encrypted_content: None,
        id: None,
        role: "user".to_string(),
        content: vec![
            ContentItem::InputAudio {
                audio: AudioReference::Inline {
                    audio_url: "data:audio/wav;base64,%%%".to_string(),
                },
            },
            ContentItem::InputAudio {
                audio: AudioReference::Inline {
                    audio_url: "data:audio/flac;base64,YXVkaW8=".to_string(),
                },
            },
        ],
        phase: None,
        internal_chat_message_metadata_passthrough: None,
    }];

    prepare_response_items(&mut items);

    assert_eq!(
        items,
        vec![ResponseItem::Message {
            encrypted_content: None,
            status: None,
            id: None,
            role: "user".to_string(),
            content: vec![
                ContentItem::InputText {
                    text: "audio content omitted because it could not be processed".to_string(),
                },
                ContentItem::InputText {
                    text: "audio content omitted because its format is not supported; use wav, mp3, m4a, webm, or ogg".to_string(),
                },
            ],
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        }]
    );
}

#[test]
fn preparation_replaces_only_failed_tool_audio_and_preserves_metadata() {
    let mut items = vec![ResponseItem::FunctionCallOutput {
        id: None,
        call_id: Some("call-1".to_string()),
        name: None,
        namespace: None,
        output: FunctionCallOutputPayload {
            body: FunctionCallOutputBody::ContentItems(vec![
                FunctionCallOutputContentItem::InputText {
                    text: "before".to_string(),
                },
                FunctionCallOutputContentItem::inline_audio(
                    "data:audio/wav;base64,YXVkaW8=".to_string(),
                ),
                FunctionCallOutputContentItem::inline_audio(
                    "data:audio/wav,not-base64".to_string(),
                ),
            ]),
            success: Some(true),
        },
        internal_chat_message_metadata_passthrough: None,
    }];

    prepare_response_items(&mut items);

    assert_eq!(
        items,
        vec![ResponseItem::FunctionCallOutput {
            id: None,
            call_id: Some("call-1".to_string()),
            name: None,
            namespace: None,
            output: FunctionCallOutputPayload {
                body: FunctionCallOutputBody::ContentItems(vec![
                    FunctionCallOutputContentItem::InputText {
                        text: "before".to_string(),
                    },
                    FunctionCallOutputContentItem::inline_audio(
                        "data:audio/wav;base64,YXVkaW8=".to_string()
                    ),
                    FunctionCallOutputContentItem::InputText {
                        text: "audio content omitted because it could not be processed".to_string(),
                    },
                ]),
                success: Some(true),
            },
            internal_chat_message_metadata_passthrough: None,
        }]
    );
}

#[test]
fn preparation_errors_map_to_expected_placeholders() {
    let cases = [
        (
            AudioPreparationError::InvalidDataUrl {
                reason: "details remain in logs",
            },
            "audio content omitted because it could not be processed",
        ),
        (
            AudioPreparationError::UnsupportedFormat,
            "audio content omitted because its format is not supported; use wav, mp3, m4a, webm, or ogg",
        ),
        (
            AudioPreparationError::AudioTooLarge { size: usize::MAX },
            "audio content omitted because it exceeded the supported size limit; use a smaller audio file",
        ),
    ];

    for (error, expected) in cases {
        assert_eq!(error.placeholder(), expected);
    }
}

#[test]
fn file_audio_uses_the_measured_length_or_the_full_file_budget() {
    use std::time::Duration;
    for (duration, expected) in [
        (None, 12_000),
        (Some(Duration::ZERO), 12_000),
        (Some(Duration::from_nanos(1)), 1),
        (Some(Duration::from_secs(2)), 20),
        (Some(Duration::from_millis(2_001)), 21),
        (Some(Duration::from_secs(20 * 60)), 12_000),
        (Some(Duration::MAX), 12_000),
    ] {
        assert_eq!(super::estimate_file_audio_tokens(duration), expected);
    }
}

#[test]
fn audio_data_url_encodes_all_padding_lengths_directly_into_the_url() {
    for (bytes, expected) in [(b"a".as_slice(), "YQ=="), (b"ab", "YWI="), (b"abc", "YWJj")] {
        assert_eq!(
            super::audio_data_url("audio/wav", bytes),
            format!("data:audio/wav;base64,{expected}")
        );
    }
}

fn pcm16_wav(rate: u32, frames: u32) -> Vec<u8> {
    let data_len = 2 * frames;
    let mut wav = b"RIFF".to_vec();
    wav.extend((36 + data_len).to_le_bytes());
    wav.extend(b"WAVEfmt ");
    wav.extend(16u32.to_le_bytes());
    wav.extend(1u16.to_le_bytes());
    wav.extend(1u16.to_le_bytes());
    wav.extend(rate.to_le_bytes());
    wav.extend((2 * rate).to_le_bytes());
    wav.extend(2u16.to_le_bytes());
    wav.extend(16u16.to_le_bytes());
    wav.extend(b"data");
    wav.extend(data_len.to_le_bytes());
    wav.resize(44 + data_len as usize, /*value*/ 0);
    wav
}

#[test]
fn streamed_wav_uses_the_audio_frames_without_rewriting_the_header() {
    let mut wav = pcm16_wav(/*rate*/ 24_000, /*frames*/ 120_000);
    wav[4..8].fill(0xff);
    wav[40..44].fill(0xff);
    // FFmpeg can emit metadata before the audio. RIFF chunks have even padding.
    drop(wav.splice(36..36, *b"LIST\x04\0\0\0INFOJUNK\x01\0\0\0x\0"));
    let mut url = audio_data_url("audio/wav", &wav);
    let prepared = prepare_inline_audio(&mut url).unwrap();
    assert_eq!(prepared.token_count(&url), 50);
    assert_eq!(audio_sample_count(&url), Some(120_000));
    assert_eq!(cached_audio_sample_count(&url), Some(120_000));
    assert_eq!(estimate_inline_audio_context_tokens(&url), 50);
    assert_eq!(prepared.bytes, wav);
    assert_eq!(url, audio_data_url("audio/wav", &wav));
}

#[test]
fn streamed_float16_wav_keeps_the_encoded_size_estimate() {
    let mut wav = pcm16_wav(/*rate*/ 24_000, /*frames*/ 2_400);
    wav[4..8].fill(0xff);
    // Claim IEEE float while keeping a consistent 16-bit stride and byte rate.
    wav[20..22].copy_from_slice(&3u16.to_le_bytes());
    wav[40..44].fill(0xff);
    let audio_url = audio_data_url("audio/wav", &wav);
    let encoded_cost = approx_token_count(&audio_url);
    let audio = AudioReference::Inline { audio_url };
    assert_eq!(
        estimate_tool_audio_tokens_without_cache(&audio),
        encoded_cost
    );
    assert_eq!(estimate_tool_audio_tokens(&audio), encoded_cost);
}

#[test]
fn streamed_wav_requires_consistent_frames() {
    let mut wav = pcm16_wav(/*rate*/ 48_000, /*frames*/ 4_800);
    wav[40..44].fill(0xff);
    let samples = |bytes: &[u8]| audio_sample_count(&audio_data_url("audio/x-wav", bytes));
    // Symphonia rejects a data chunk that extends beyond a finite RIFF.
    assert_eq!(samples(&wav), None);
    wav[4..8].fill(0xff);
    assert_eq!(samples(&wav), Some(2_400));
    assert_eq!(samples(&wav[..wav.len() - 1]), None);
    wav[32..34].copy_from_slice(&4u16.to_le_bytes());
    assert_eq!(samples(&wav), None);
}

fn short_riff() -> Vec<u8> {
    // 22.656 seconds of mono PCM16 with the RIFF length four bytes short.
    let mut wav = pcm16_wav(/*rate*/ 48_000, /*frames*/ 1_087_488);
    let short_size = (wav.len() - 12) as u32;
    wav[4..8].copy_from_slice(&short_size.to_le_bytes());
    wav
}

#[test]
fn short_riff_estimate_matches_valid_without_modifying_inline_payload() {
    let mut wav = short_riff();
    let mut url = audio_data_url("audio/wav", &wav);
    assert_eq!(short_pcm16_riff_samples(&wav), Some(543_744));
    assert_eq!(estimate_inline_audio_context_tokens(&url), 227);
    assert_eq!(cached_audio_sample_count(&url), None);
    let prepared = prepare_inline_audio(&mut url).unwrap();
    assert_eq!(prepared.token_count(&url), approx_token_count(&url));
    assert_eq!(prepared.bytes, wav);
    assert_eq!(url, audio_data_url("audio/wav", &wav));
    let size = (wav.len() - 8) as u32;
    wav[4..8].copy_from_slice(&size.to_le_bytes());
    assert_eq!(short_pcm16_riff_samples(&wav), None);
    assert_eq!(
        estimate_inline_audio_context_tokens(&audio_data_url("audio/wav", &wav)),
        227
    );
}

#[test]
fn short_riff_recovery_requires_matching_header_and_payload() {
    let mut wav = short_riff();
    for i in [0, 4, 8, 12, 16, 20, 22, 24, 28, 32, 34, 36, 40] {
        wav[i] ^= 1;
        assert_eq!(short_pcm16_riff_samples(&wav), None);
        wav[i] ^= 1;
    }
    wav.pop();
    assert_eq!(short_pcm16_riff_samples(&wav), None);
    assert_eq!(short_pcm16_riff_samples(&wav[..43]), None);
}

#[test]
fn small_unreadable_audio_keeps_its_encoded_size_estimate() {
    let url = audio_data_url("audio/wav", b"not audio");
    assert_eq!(
        estimate_inline_audio_context_tokens(&url),
        approx_token_count(&url)
    );
}

#[test]
fn unreadable_audio_is_capped_only_for_context_estimates() {
    for mime in ["audio/wav", "audio/mpeg"] {
        let mut url = audio_data_url(mime, &[0; 48_000]);
        let encoded_cost = approx_token_count(&url);
        assert!(encoded_cost > 16_000);
        assert_eq!(estimate_inline_audio_context_tokens(&url), 12_000);
        let prepared = prepare_inline_audio(&mut url).unwrap();
        assert_eq!(prepared.token_count(&url), encoded_cost);
        let audio = AudioReference::Inline { audio_url: url };
        assert_eq!(estimate_tool_audio_tokens(&audio), encoded_cost);
        assert_eq!(
            estimate_tool_audio_tokens_without_cache(&audio),
            encoded_cost
        );
    }
}

#[test]
fn measured_inline_audio_is_not_capped_by_the_fallback() {
    // One sample per second keeps the fixture small.
    let wav = pcm16_wav(/*rate*/ 1, MAX_AUDIO_SECONDS as u32 + 1);
    assert_eq!(
        estimate_inline_audio_context_tokens(&audio_data_url("audio/wav", &wav)),
        12_010
    );
}
