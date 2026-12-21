#![cfg(test)]
//! Verifies the Voice Backend request preserves the typed payload and thread scope.

use super::ClientRequest;
use super::ClientRequestSerializationScope;
use super::v2::ThreadRealtimeStartTransport;
use pretty_assertions::assert_eq;
use serde_json::json;

#[test]
fn voice_backend_start_preserves_the_start_payload_and_serializes_with_its_thread() {
    let request: ClientRequest = serde_json::from_value(json!({
        "id": 41,
        "method": "thread/realtime/start",
        "params": {
            "threadId": "thread-voice",
            "outputModality": "audio",
            "backendReasoningStatus": true,
            "voiceSessionId": "voice-session",
            "version": "v3",
            "transport": {"type": "existingCall", "callId": "live_voice", "useVoiceBackendObserver": true}
        }
    }))
    .unwrap();
    assert_eq!(
        request.serialization_scope(),
        Some(ClientRequestSerializationScope::Thread {
            thread_id: "thread-voice".to_string(),
        })
    );
    let encoded = serde_json::to_value(&request).unwrap();
    let decoded: ClientRequest = serde_json::from_value(encoded.clone()).unwrap();
    assert_eq!(serde_json::to_value(decoded).unwrap(), encoded);
    assert_eq!(
        encoded["params"]["transport"],
        json!({"type": "existingCall", "callId": "live_voice", "useVoiceBackendObserver": true})
    );
    assert_eq!(encoded["params"]["backendReasoningStatus"], json!(true));
}

#[test]
fn existing_call_uses_the_default_observer_for_omitted_or_false() {
    let ordinary = json!({"type": "existingCall", "callId": "rtc_ordinary"});
    let mut explicit_false = ordinary.clone();
    explicit_false["useVoiceBackendObserver"] = json!(false);
    for wire in [ordinary.clone(), explicit_false] {
        let transport: ThreadRealtimeStartTransport = serde_json::from_value(wire).unwrap();
        assert_eq!(
            transport,
            ThreadRealtimeStartTransport::ExistingCall {
                call_id: "rtc_ordinary".to_string(),
                use_voice_backend_observer: false,
            }
        );
        assert_eq!(serde_json::to_value(transport).unwrap(), ordinary);
    }
}
