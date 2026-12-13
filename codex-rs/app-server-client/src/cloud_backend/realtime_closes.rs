//! Forward native voice events on the active Cloud thread. A local stop can
//! arrive before native Started or Closed. Report the close once and allow the
//! final caption to arrive without reopening the voice widget.

use super::send_notification;
use crate::AppServerEvent;
use codex_app_server_protocol as rpc;
use codex_app_server_protocol::ServerNotification as Notification;
use codex_cloud_client::VoiceEvent;
use codex_protocol::protocol::RealtimeConversationVersion;
use std::sync::Mutex;
use tokio::sync::mpsc::UnboundedSender;

#[derive(Default)]
pub(super) struct Closes(Mutex<Option<Call>>);

struct Call {
    session_id: String,
    thread: String,
    // Has the control worker reported Closed to the TUI already?
    locally_closed: bool,
    native: Native,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Native {
    AwaitingStart,
    Started,
    Ended,
}

impl Closes {
    pub(super) fn start(&self, thread: &str, session_id: &str) {
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Call {
            session_id: session_id.into(),
            thread: thread.into(),
            locally_closed: false,
            native: Native::AwaitingStart,
        });
    }

    pub(super) fn local(
        &self,
        output: &UnboundedSender<AppServerEvent>,
        thread: &str,
        reason: &str,
    ) {
        let mut owner = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(call) = owner.as_mut().filter(|c| c.thread == thread) {
            if call.locally_closed || call.native == Native::Ended {
                return;
            }
            call.locally_closed = true;
        }
        send_notification(output, closed(thread.into(), Some(reason.into())));
    }

    pub(super) fn native(
        &self,
        output: &UnboundedSender<AppServerEvent>,
        thread_id: String,
        event: VoiceEvent,
    ) {
        let mut owner = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(call) = owner.as_mut().filter(|c| c.thread == thread_id) else {
            return;
        };
        let active = call.native == Native::Started;
        let notification = match event {
            VoiceEvent::Started {
                session_id,
                version,
            } if call.native == Native::AwaitingStart => {
                if session_id.as_ref() != Some(&call.session_id) {
                    return;
                }
                let version = match version {
                    1 => RealtimeConversationVersion::V1,
                    2 => RealtimeConversationVersion::V2,
                    3 => RealtimeConversationVersion::V3,
                    _ => return,
                };
                call.native = Native::Started;
                if call.locally_closed {
                    return; // Drain captions, but don't restart a stopped widget.
                }
                Notification::ThreadRealtimeStarted(rpc::ThreadRealtimeStartedNotification {
                    thread_id,
                    realtime_session_id: session_id,
                    version,
                })
            }
            VoiceEvent::Closed { reason } if active => {
                call.native = Native::Ended;
                if call.locally_closed {
                    return;
                }
                closed(thread_id, reason)
            }
            VoiceEvent::TranscriptDone { role, text } if active => {
                Notification::ThreadRealtimeTranscriptDone(
                    rpc::ThreadRealtimeTranscriptDoneNotification {
                        thread_id,
                        role,
                        text,
                    },
                )
            }
            VoiceEvent::TranscriptDelta { role, delta } if active && !call.locally_closed => {
                Notification::ThreadRealtimeTranscriptDelta(
                    rpc::ThreadRealtimeTranscriptDeltaNotification {
                        thread_id,
                        role,
                        delta,
                    },
                )
            }
            VoiceEvent::Error(message) if active && !call.locally_closed => {
                Notification::ThreadRealtimeError(rpc::ThreadRealtimeErrorNotification {
                    thread_id,
                    message,
                })
            }
            _ => return,
        };
        send_notification(output, notification);
    }
}

fn closed(thread_id: String, reason: Option<String>) -> Notification {
    Notification::ThreadRealtimeClosed(rpc::ThreadRealtimeClosedNotification { thread_id, reason })
}

#[cfg(test)]
#[path = "realtime_closes_tests.rs"]
mod tests;
