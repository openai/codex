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
