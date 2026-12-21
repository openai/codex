//! Bounded same-build controls and redacted signaling; audio never crosses this pipe.

use std::ffi::OsString;
use std::io;
use std::io::Read;

use serde::Deserialize;
use serde::Serialize;

pub const MAX_FRAME_BYTES: usize = 128 * 1024;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AudioControls {
    pub microphone_muted: bool,
    pub speaker_suppressed: bool,
}

/// Peaks contain levels only, never retained audio or backend messages.
#[derive(Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AudioState {
    pub microphone_peak: u16,
    pub speaker_peak: u16,
}

/// Direction of a local audio device, shared by enumeration and capture/playback selection.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum AudioDeviceKind {
    Input,
    Output,
}

/// Local device preferences fixed for the lifetime of a voice conversation.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AudioDeviceSelection {
    pub microphone: Option<String>,
    pub speaker: Option<String>,
    pub channel: Option<Vec<std::num::NonZeroU16>>,
}

/// Local device metadata; enumeration never opens streams.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AudioDevice {
    pub name: String,
    pub channels: u16,
    pub is_default: bool,
}

/// SDP contains ICE credentials. Bound it at construction and never expose it in diagnostics.
#[derive(Deserialize, PartialEq, Serialize)]
#[serde(try_from = "String")]
pub struct SessionDescription(String);

impl TryFrom<String> for SessionDescription {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if value.is_empty() || value.len() > 64 * 1024 {
            return Err("invalid voice session description length");
        }
        Ok(Self(value))
    }
}

impl std::fmt::Debug for SessionDescription {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SessionDescription([REDACTED])")
    }
}

impl SessionDescription {
    pub fn into_sdp(self) -> String {
        self.0
    }
}

/// Bind the ordered data channel to the same application as the fresh SDP offer.
#[derive(Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CallBootstrap {
    thread_id: String,
    model: String,
}

impl CallBootstrap {
    pub fn new(thread_id: &str, model: &str) -> Self {
        Self {
            thread_id: thread_id.to_owned(),
            model: model.to_owned(),
        }
    }

    pub fn event(&self) -> String {
        serde_json::json!({
            "type": "application.event",
            "event": {
                "type": "application.call.bootstrap",
                "app": {"product":"codex", "model":self.model},
                "app_prewarm": {"thread_id":self.thread_id},
            }
        })
        .to_string()
    }
}

impl std::fmt::Debug for CallBootstrap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CallBootstrap").finish_non_exhaustive()
    }
}

/// Fixed child settings prevent native initialization from scanning system plugins or caches.
pub const RUNTIME_ENVIRONMENT: [(&str, &str); 7] = [
    ("GST_PLUGIN_PATH", ""),
    ("GST_PLUGIN_PATH_1_0", ""),
    ("GST_PLUGIN_SYSTEM_PATH", ""),
    ("GST_PLUGIN_SYSTEM_PATH_1_0", ""),
    (
        "GST_REGISTRY",
        if cfg!(windows) { "NUL" } else { "/dev/null" },
    ),
    ("GST_REGISTRY_UPDATE", "no"),
    ("GST_REGISTRY_FORK", "no"),
];

#[derive(Debug, Deserialize, PartialEq, Serialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum Message {
    Hello {
        protocol: u32,
        build_commit: String,
    },
    Ready {},
    InitializeRuntime {},
    RuntimeReady {},
    ClaimVoice {
        lock_path: OsString,
    },
    VoiceClaimed {},
    StartTransport {},
    Offer {
        sdp: SessionDescription,
    },
    ApplyAnswer {
        /// The peer must apply this answer before opening either audio device.
        sdp: SessionDescription,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bootstrap: Option<CallBootstrap>,
    },
    TransportReady {},
    TransportTimedOut {},
    ListDevices {
        kind: AudioDeviceKind,
    },
    DeviceList {
        devices: Vec<AudioDevice>,
    },
    OpenDevices {
        selection: AudioDeviceSelection,
    },
    DevicesOpened {},
    SetAudioControls {
        controls: AudioControls,
    },
    AudioControlsApplied {},
    InspectAudio {},
    AudioState {
        state: AudioState,
    },
    Close {},
    Closed {},
}

#[cfg(test)]
#[path = "protocol_tests.rs"]
mod tests;

pub fn encode_frame(message: &Message) -> io::Result<Vec<u8>> {
    let payload = serde_json::to_vec(message)?;
    if payload.len() > MAX_FRAME_BYTES {
        return Err(io::Error::other("voice frame exceeds limit"));
    }
    let mut frame = (payload.len() as u32).to_be_bytes().to_vec();
    frame.extend(payload);
    Ok(frame)
}

pub fn decode_frame(frame: &[u8]) -> io::Result<Option<Message>> {
    let [a, b, c, d, ..] = frame else {
        return Ok(None);
    };
    let length = u32::from_be_bytes([*a, *b, *c, *d]) as usize;
    if length > MAX_FRAME_BYTES || frame.len() > length + 4 {
        return Err(io::Error::other("invalid voice frame length"));
    }
    frame
        .get(4..length + 4)
        .map(serde_json::from_slice)
        .transpose()
        .map_err(|_| io::Error::other("invalid voice frame"))
}

pub fn read_message(reader: &mut impl Read) -> io::Result<Option<Message>> {
    let mut header = [0; 4];
    match reader.read_exact(&mut header[..1]) {
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        result => result?,
    }
    reader.read_exact(&mut header[1..])?;
    decode_frame(&header)?;
    let length = u32::from_be_bytes(header) as usize;
    let mut frame = header.to_vec();
    frame.resize(length + 4, /*value*/ 0);
    reader.read_exact(&mut frame[4..])?;
    decode_frame(&frame)
}
