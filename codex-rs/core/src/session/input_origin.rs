//! Live attribution for input committed to a turn's history.

use super::turn_context::TurnContext;
use codex_extension_api::NativeRealtimeOrigin;

pub(super) fn voice_origin(media_call_id: Option<&str>) -> NativeRealtimeOrigin {
    match media_call_id {
        Some(id)
            if !id.is_empty()
                && id.len() <= 256
                && id
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_')) =>
        {
            NativeRealtimeOrigin::Voice {
                media_call_id: id.to_owned(),
            }
        }
        _ => NativeRealtimeOrigin::Ambiguous,
    }
}

/// Transcript-only input constrains the source but cannot authorize a tool.
/// A matching accepted handoff can confirm it in either order.
pub(crate) enum InputOrigin {
    Accepted(NativeRealtimeOrigin),
    Transcript(NativeRealtimeOrigin),
}

impl InputOrigin {
    pub(crate) const UNKNOWN: Self = Self::Accepted(NativeRealtimeOrigin::Ambiguous);

    pub(crate) fn transcript(media_call_id: Option<&str>) -> Self {
        Self::Transcript(voice_origin(media_call_id))
    }

    fn source(&self) -> &NativeRealtimeOrigin {
        match self {
            Self::Accepted(source) | Self::Transcript(source) => source,
        }
    }

    /// Call under the history lock, or before publishing a recovered turn.
    pub(super) fn record(self, turn: &TurnContext) {
        let next = match turn.extension_data.get::<Self>().as_deref() {
            Some(current) if current.source() != self.source() => Self::UNKNOWN,
            Some(Self::Accepted(_)) => return,
            Some(Self::Transcript(_)) | None => self,
        };
        turn.extension_data.insert(next);
    }

    pub(super) fn for_tools(turn: &TurnContext) -> NativeRealtimeOrigin {
        match turn.extension_data.get::<Self>().as_deref() {
            Some(Self::Accepted(source)) => source.clone(),
            Some(Self::Transcript(_)) | None => NativeRealtimeOrigin::Ambiguous,
        }
    }
}
