#![cfg(test)]
//! Native and signaling sockets deliver independently: exercise both orderings.

use super::*;
use pretty_assertions::assert_eq;
use tokio::sync::mpsc;

fn started(id: &str) -> VoiceEvent {
    VoiceEvent::Started {
        version: 3,
        session_id: Some(id.into()),
    }
}

#[test]
fn locally_stopped_call_can_finish_its_caption_in_either_start_order() {
    for native_first in [true, false] {
        let closes = Closes::default();
        let (output, mut inbox) = mpsc::unbounded_channel();
        let native = |e| closes.native(&output, "t".into(), e);
        let caption = VoiceEvent::TranscriptDone {
            role: "assistant".into(),
            text: "final words".into(),
        };
        let remote_closed = VoiceEvent::Closed { reason: None };

        closes.start("t", "ours");

        if native_first {
            native(started("ours"));
            assert!(inbox.try_recv().is_ok());
        }
        closes.local(&output, "t", "requested");
        assert!(inbox.try_recv().is_ok());
        if !native_first {
            native(caption.clone()); // The native stream has yet to start.
            native(started("ours")); // Must not reopen the widget.
        }
        native(VoiceEvent::TranscriptDelta {
            role: "assistant".into(),
            delta: "partial".into(),
        });
        native(caption.clone());
        let AppServerEvent::ServerNotification(done) = inbox.try_recv().unwrap() else {
            panic!("expected caption")
        };
        let Notification::ThreadRealtimeTranscriptDone(done) = *done else {
            panic!("expected final caption")
        };
        assert_eq!(
            done,
            rpc::ThreadRealtimeTranscriptDoneNotification {
                thread_id: "t".into(),
                role: "assistant".into(),
                text: "final words".into(),
            }
        );
        native(remote_closed);
        native(caption);
        closes.local(&output, "t", "requested");
        assert!(inbox.try_recv().is_err());
    }
}

#[test]
fn native_voice_events_follow_the_active_thread_lifecycle() {
    let closes = Closes::default();
    let (output, mut inbox) = mpsc::unbounded_channel();
    let native = |e| closes.native(&output, "t".into(), e);
    let events = [
        VoiceEvent::TranscriptDelta {
            role: "user".into(),
            delta: "Hi".into(),
        },
        VoiceEvent::Error("failed".into()),
    ];
    native(started("before-registration"));
    closes.start("t", "previous");
    closes.start("t", "native-session");
    native(VoiceEvent::Started {
        session_id: None,
        version: 3,
    });
    native(VoiceEvent::Closed { reason: None });
    native(started("previous"));
    native(VoiceEvent::Closed { reason: None });
    closes.native(&output, "another-thread".into(), started("another-call"));
    for event in events.clone() {
        native(event);
    }
    assert!(inbox.try_recv().is_err());

    native(started("native-session"));
    let AppServerEvent::ServerNotification(start) = inbox.try_recv().unwrap() else {
        panic!("expected voice started")
    };
    let Notification::ThreadRealtimeStarted(start) = *start else {
        panic!("expected voice started")
    };
    assert_eq!(
        start,
        rpc::ThreadRealtimeStartedNotification {
            thread_id: "t".into(),
            realtime_session_id: Some("native-session".into()),
            version: RealtimeConversationVersion::V3,
        }
    );
    for event in events.clone() {
        native(event);
        assert!(inbox.try_recv().is_ok());
    }
    native(VoiceEvent::Closed { reason: None });
    assert!(inbox.try_recv().is_ok());
    for event in events {
        native(event);
    }
    closes.local(&output, "t", "requested");
    assert!(inbox.try_recv().is_err());
}

#[test]
fn replacing_a_live_only_stream_closes_the_previous_voice_stream() {
    use super::super::Replies;
    use super::super::realtime::Command;
    let (voice, mut commands) = mpsc::unbounded_channel();
    let mut replies = Replies {
        voice: Some(voice),
        ..Default::default()
    };
    let (output, mut inbox) = mpsc::unbounded_channel();
    let replace = |r: &mut Replies| {
        r.install_replacement("t", (Box::pin(futures::stream::pending()), None), &output);
    };
    replace(&mut replies);
    assert!(commands.try_recv().is_err());

    // A prepared stream can replace a reconnected stream before Started arrives.
    replies.voice_closes.start("t", "pending");
    replace(&mut replies);
    assert!(matches!(commands.try_recv(), Ok(Command::Unload(id)) if id == "t"));
    assert!(inbox.try_recv().is_err()); // The worker reports the result of cancellation.

    replies.voice_closes.start("t", "ours");
    replies
        .voice_closes
        .native(&output, "t".into(), started("ours"));
    inbox.try_recv().unwrap();

    // The old stream delivered no native Closed before replacement.
    replace(&mut replies);
    assert!(matches!(commands.try_recv(), Ok(Command::Unload(id)) if id == "t"));
    replies.voice_closes.native(
        &output,
        "t".into(),
        VoiceEvent::TranscriptDone {
            role: "user".into(),
            text: "caption after replacement".into(),
        },
    );
    let AppServerEvent::ServerNotification(close) = inbox.try_recv().unwrap() else {
        panic!("expected voice closed")
    };
    let Notification::ThreadRealtimeClosed(close) = *close else {
        panic!("expected voice closed")
    };
    assert_eq!(
        close,
        rpc::ThreadRealtimeClosedNotification {
            thread_id: "t".into(),
            reason: Some("transport_closed".into()),
        }
    );
    assert!(inbox.try_recv().is_err());

    replies.voice_closes.start("t", "new");
    replies
        .voice_closes
        .native(&output, "t".into(), started("new"));
    let AppServerEvent::ServerNotification(event) = inbox.try_recv().unwrap() else {
        panic!("expected fresh start")
    };
    assert!(matches!(*event, Notification::ThreadRealtimeStarted(_)));
}
