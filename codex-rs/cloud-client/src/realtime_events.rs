//! Decode the voice lifecycle and captions from ASB's native Notification.value oneof.
//! Media flows over the TUI's WebRTC connection, never the transcript stream.

use super::DecodeFailure;
use super::TranscriptUpdate;
use super::required;
use crate::transcript_wire::Envelope;
use crate::transcript_wire::SelectedMessages;
use crate::transcript_wire::merge_messages;
use prost::Message;

#[derive(Clone, PartialEq, Eq)]
pub enum VoiceEvent {
    Started {
        session_id: Option<String>,
        version: i32,
    },
    TranscriptDelta {
        role: String,
        delta: String,
    },
    TranscriptDone {
        role: String,
        text: String,
    },
    Error(String),
    Closed {
        reason: Option<String>,
    },
}

// Error and Closed share field numbers. Only Started defines the version field.
#[derive(Clone, Message)]
#[prost(skip_debug)]
struct Lifecycle {
    #[prost(string, optional, tag = "1")]
    detail: Option<String>,
    #[prost(string, optional, tag = "2")]
    thread_id: Option<String>,
}

#[derive(Clone, Message)]
#[prost(skip_debug)]
struct Started {
    #[prost(string, optional, tag = "1")]
    session_id: Option<String>,
    #[prost(string, optional, tag = "2")]
    thread_id: Option<String>,
    #[prost(int32, optional, tag = "3")]
    version: Option<i32>,
}

// TranscriptDelta orders its fields (delta, role); TranscriptDone uses (role, text).
#[derive(Clone, Message)]
#[prost(skip_debug)]
struct Caption {
    #[prost(string, optional, tag = "1")]
    first: Option<String>,
    #[prost(string, optional, tag = "2")]
    second: Option<String>,
    #[prost(string, optional, tag = "3")]
    thread_id: Option<String>,
}

pub(super) fn decode(
    tag: u32,
    values: SelectedMessages<'_>,
) -> Result<(String, Option<i64>, TranscriptUpdate), DecodeFailure> {
    if tag == 70 {
        let envelope = merge_messages::<Envelope<Started>>(values)?;
        let params = required(envelope.params)?;
        return Ok((
            required(params.thread_id)?,
            envelope.emitted_at_ms,
            TranscriptUpdate::Voice(VoiceEvent::Started {
                session_id: params.session_id,
                version: required(params.version)?,
            }),
        ));
    }
    if matches!(tag, 75 | 76) {
        let envelope = merge_messages::<Envelope<Caption>>(values)?;
        let caption = required(envelope.params)?;
        let first = required(caption.first)?;
        let second = required(caption.second)?;
        let event = if tag == 75 {
            VoiceEvent::TranscriptDelta {
                delta: first,
                role: second,
            }
        } else {
            VoiceEvent::TranscriptDone {
                role: first,
                text: second,
            }
        };
        return Ok((
            required(caption.thread_id)?,
            envelope.emitted_at_ms,
            TranscriptUpdate::Voice(event),
        ));
    }
    let envelope = merge_messages::<Envelope<Lifecycle>>(values)?;
    let params = required(envelope.params)?;
    let event = match tag {
        79 => VoiceEvent::Error(required(params.detail)?),
        80 => VoiceEvent::Closed {
            reason: params.detail,
        },
        _ => unreachable!("caller selects voice notification tags"),
    };
    Ok((
        required(params.thread_id)?,
        envelope.emitted_at_ms,
        TranscriptUpdate::Voice(event),
    ))
}
