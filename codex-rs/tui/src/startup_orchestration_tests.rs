#![cfg(test)]

use super::DaemonEligibility;
use super::LoaderOverrides;
use super::daemon_startup;
use super::safe_to_log;
use pretty_assertions::assert_eq;
use std::sync::Mutex;
use tokio_tungstenite::tungstenite;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::prelude::*;
use tungstenite::client::IntoClientRequest;

#[test]
fn websocket_credentials_and_payloads_are_not_recorded_even_at_trace() {
    static RECORDED: Mutex<Vec<u8>> = Mutex::new(Vec::new());
    for apply_filter in [false, true] {
        let subscriber = tracing_subscriber::registry()
            .with(tracing_subscriber::fmt::layer().with_writer(|| RECORDED.make_writer()))
            .with(apply_filter.then(|| tracing_subscriber::filter::filter_fn(safe_to_log)));
        let _guard = subscriber.set_default();
        let mut request = "wss://example.test/".into_client_request().unwrap();
        request.headers_mut().insert(
            tungstenite::http::header::AUTHORIZATION,
            "Bearer private-fixture".parse().unwrap(),
        );
        let _wire =
            tungstenite::handshake::client::generate_request(request, /*extensions*/ None).unwrap();
        let mut socket = tungstenite::WebSocket::from_raw_socket(
            std::io::Cursor::new(b"\x81\x0bsdp:private".to_vec()),
            tungstenite::protocol::Role::Client,
            /*config*/ None,
        );
        assert_eq!(
            socket.read().unwrap().into_text().unwrap().as_str(),
            "sdp:private"
        );
        let mut socket = tungstenite::WebSocket::from_raw_socket(
            std::io::Cursor::new(b"\x88\x0f\x03\xe8private-close".to_vec()),
            tungstenite::protocol::Role::Client,
            /*config*/ None,
        );
        assert!(matches!(
            socket.read().unwrap(),
            tungstenite::Message::Close(_)
        ));
        tracing::debug!(target: "tungstenite::handshake::client", "handshake diagnostics");
        tracing::trace!(target: "codex_tui", "unrelated trace");
        let logs = String::from_utf8(std::mem::take(&mut *RECORDED.lock().unwrap())).unwrap();
        assert!(logs.contains("handshake diagnostics"));
        assert!(logs.contains("unrelated trace"));
        for secret in [
            "private-fixture",
            "sdp:private",
            "private-close",
            "7364703a70726976617465",
        ] {
            assert_eq!(logs.contains(secret), !apply_filter, "{secret}");
        }
    }
}

#[test]
fn embedded_override_classification_needs_no_wizard_auth() {
    let overrides = [("web_search".into(), toml::Value::String("live".into()))];
    let excluded = |kv: &[_]| {
        daemon_startup::config_exclusion(
            kv,
            &LoaderOverrides::default(),
            /*strict_config*/ false,
            /*bypass_hook_trust*/ false,
        )
        .is_some()
    };
    let mut eligibility = DaemonEligibility {
        excluded: excluded(&overrides),
        overrides_block_discovery: excluded(&overrides) && !excluded(&[]),
        overrides_may_block_auto_start: false,
        wizard_possible: false,
    };
    assert_eq!(eligibility.override_label("in_process"), "discovery_only");
    eligibility.overrides_may_block_auto_start = true;
    assert_eq!(eligibility.override_label("in_process"), "auto_start");
    eligibility.wizard_possible = true;
    assert!(!eligibility.needs_wizard_auth());
    assert_eq!(
        eligibility.override_label("in_process"),
        "auto_start_unknown"
    );
    assert_eq!(eligibility.override_label("unconfirmed"), "none");
}
