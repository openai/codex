#![cfg(test)]
//! Tests local connection admission and host-owned observer endpoint validation.

use super::*;
use pretty_assertions::assert_eq;
use test_case::test_case;

#[test]
fn only_local_connections_can_select_the_host_endpoint() {
    for origin in [ConnectionOrigin::Stdio, ConnectionOrigin::InProcess] {
        assert_eq!(
            validate_endpoint(
                origin,
                Some("http://127.0.0.1:8131/api/codex/realtime/voice/live")
            ),
            Ok("http://127.0.0.1:8131/api/codex/realtime/voice/live".to_string())
        );
    }
    for origin in [ConnectionOrigin::WebSocket, ConnectionOrigin::RemoteControl] {
        assert_eq!(
            validate_endpoint(origin, Some("http://127.0.0.1:8131/live")),
            Err("Voice Backend requires a local app-server connection")
        );
    }
}

#[test_case("https://chatgpt.com"; "production")]
fn voice_backend_requires_the_exact_chatgpt_route_and_a_local_client(root: &str) {
    let endpoint = format!("{root}/backend-api/codex-voice/live");
    assert_eq!(
        validate_endpoint(ConnectionOrigin::Stdio, Some(&endpoint)),
        Ok(endpoint.clone())
    );
    assert!(validate_endpoint(ConnectionOrigin::WebSocket, Some(&endpoint)).is_err());
}

#[test]
fn preview_requires_an_explicit_trusted_endpoint() {
    assert_eq!(
        observer_url(
            ConnectionOrigin::Stdio,
            "https://chatgpt.com",
            "rtc_preview",
            /*configured*/ None
        ),
        Err("Voice Backend is not configured on this host")
    );
    for endpoint in [
        "https://example.com/live",
        "http://chatgpt.com/backend-api/codex-voice/live",
        "https://chatgpt.com.evil.example/backend-api/codex-voice/live",
        "https://chatgpt.com:8443/backend-api/codex-voice/live",
        "https://user@chatgpt.com/backend-api/codex-voice/live",
        "https://chatgpt.com/backend-api/other/live",
        "https://chatgpt.com/backend-api/codex-voice/live?debug",
        "https://chatgpt.com/backend-api/codex-voice/live#fragment",
        "http://127.0.0.1.evil.example/live",
        "ws://127.0.0.1/live",
        "http://user:secret@localhost/live",
        "http://localhost/live?token=secret",
        "http://localhost/live#fragment",
        "invalid",
    ] {
        assert!(validate_endpoint(ConnectionOrigin::Stdio, Some(endpoint)).is_err());
    }
    assert_eq!(
        validate_endpoint(ConnectionOrigin::Stdio, Some("https://[::1]:8131/live")),
        Ok("https://[::1]:8131/live".to_string())
    );
}

#[test_case("https://chatgpt.com"; "production")]
fn desktop_live_uses_the_gateway_unless_the_host_provides_an_override(root: &str) {
    let call_id = "live_u87_abcd123";
    let base = format!("{root}/backend-api");
    assert_eq!(
        observer_url(
            ConnectionOrigin::Stdio,
            &base,
            call_id,
            /*configured*/ None
        ),
        Ok(format!("{base}/codex-voice/live"))
    );
    for origin in [ConnectionOrigin::WebSocket, ConnectionOrigin::RemoteControl] {
        assert!(observer_url(origin, &base, call_id, /*configured*/ None).is_err());
    }
}

#[test]
fn desktop_live_checks_host_overrides() {
    let call_id = "live_u87_abcd123";
    let local = "http://127.0.0.1:8131/v1/live";
    assert_eq!(
        observer_url(
            ConnectionOrigin::Stdio,
            "https://chatgpt.com",
            call_id,
            Some(local)
        ),
        Ok(local.to_string())
    );
    assert!(
        observer_url(
            ConnectionOrigin::Stdio,
            "https://example.com",
            call_id,
            /*configured*/ None
        )
        .is_err()
    );
    assert!(
        observer_url(
            ConnectionOrigin::Stdio,
            "https://chatgpt.com",
            call_id,
            Some("https://example.com/live")
        )
        .is_err()
    );
}

#[test_case("https://chatgpt.com"; "production")]
fn cli_defaults_to_the_active_chatgpt_gateway_and_sideband_url(root: &str) {
    for suffix in ["", "/backend-api", "/backend-api/"] {
        assert_eq!(
            live_voice_endpoints(&format!("{root}{suffix}"), /*configured*/ None),
            Ok(LiveVoiceEndpoints {
                gateway: format!("{root}/realtime/v1"),
                sideband_url: format!("{root}/backend-api/codex-voice/live"),
            })
        );
    }
}

#[test]
fn cli_rejects_untrusted_or_uncanonical_gateways() {
    for base in [
        "https://example.com",
        "https://chatgpt.com.evil.example/backend-api",
        "https://chatgpt.com/backend-api/backend-api",
        "http://localhost:8087",
    ] {
        assert!(live_voice_endpoints(base, /*configured*/ None).is_err());
    }
}

#[test]
fn cli_gateway_and_sideband_url_must_agree_before_the_offer() {
    let production = "https://chatgpt.com";
    let endpoint = Some("https://chatgpt.com/backend-api/codex-voice/live");
    let local = Some("http://127.0.0.1:8131/v1/live");
    assert_eq!(
        live_voice_endpoints(production, endpoint),
        live_voice_endpoints(production, /*configured*/ None)
    );
    assert_eq!(
        live_voice_endpoints("http://localhost:8087/backend-api", local),
        Ok(LiveVoiceEndpoints {
            gateway: "http://localhost:8087/realtime/v1".to_string(),
            sideband_url: "http://127.0.0.1:8131/v1/live".to_string(),
        })
    );
    for root in ["http://localhost:8087", "https://example.com"] {
        assert!(live_voice_endpoints(root, endpoint).is_err());
    }
    for root in [
        production,
        "https://example.com",
        "http://user@localhost",
        "http://localhost/path",
    ] {
        assert!(live_voice_endpoints(root, local).is_err());
    }
    assert!(live_voice_endpoints(production, Some("invalid")).is_err());
    assert!(live_voice_endpoints("http://localhost:8087", Some("http://localhost/other")).is_err());
}
