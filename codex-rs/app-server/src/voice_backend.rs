//! Admits local Voice Backend connections without exposing endpoint selection to RPC clients.

use crate::error_code::invalid_request;
use crate::transport::ConnectionOrigin;
use codex_app_server_protocol::JSONRPCErrorError;
use codex_app_server_protocol::ThreadRealtimeStartParams;
use codex_app_server_protocol::ThreadRealtimeStartTransport;
use codex_protocol::protocol::RealtimeConversationVersion;
use url::Host;
use url::Url;

const ENDPOINT_ENV: &str = "CODEX_VOICE_BACKEND_URL";

pub(crate) fn observer_endpoint(
    origin: ConnectionOrigin,
    chatgpt_base_url: &str,
    mut params: ThreadRealtimeStartParams,
) -> Result<(ThreadRealtimeStartParams, Option<String>), JSONRPCErrorError> {
    // Did the client explicitly choose Voice Backend as the observer for an existing call?
    let Some(ThreadRealtimeStartTransport::ExistingCall {
        call_id,
        use_voice_backend_observer: true,
        ..
    }) = &params.transport
    else {
        return Ok((params, None));
    };

    let configured = std::env::var(ENDPOINT_ENV).ok();
    let sideband_url = observer_url(origin, chatgpt_base_url, call_id, configured.as_deref())
        .map_err(invalid_request)?;
    let version = params.version.unwrap_or(RealtimeConversationVersion::V3);
    if version != RealtimeConversationVersion::V3 {
        return Err(invalid_request("Voice Backend requires realtime v3"));
    }
    params.version = Some(version);

    Ok((params, Some(sideband_url)))
}

fn observer_url(
    origin: ConnectionOrigin,
    chatgpt_base_url: &str,
    call_id: &str,
    configured: Option<&str>,
) -> Result<String, &'static str> {
    match (origin, configured) {
        // Local Live calls default to the ChatGPT gateway. The embedded CLI also
        // pairs its offer with the observer when using a development override.
        (ConnectionOrigin::Stdio, None) | (ConnectionOrigin::InProcess, _)
            if call_id.starts_with("live_") =>
        {
            live_voice_endpoints(chatgpt_base_url, configured).map(|pair| pair.sideband_url)
        }
        // Preview calls still require an explicit endpoint.
        _ => validate_endpoint(origin, configured),
    }
}

/// Select Live only when the embedded app-server can attach the observer.
/// The CLI must choose its route before sending the non-idempotent offer.
pub fn cli_voice_gateway(chatgpt_base_url: &str) -> Option<String> {
    let configured = std::env::var(ENDPOINT_ENV).ok();
    let pair = live_voice_endpoints(chatgpt_base_url, configured.as_deref()).ok()?;
    Some(pair.gateway)
}

#[derive(Debug, PartialEq, Eq)]
struct LiveVoiceEndpoints {
    gateway: String,
    sideband_url: String,
}

fn live_voice_endpoints(
    chatgpt_base_url: &str,
    configured: Option<&str>,
) -> Result<LiveVoiceEndpoints, &'static str> {
    let base = chatgpt_base_url.trim_end_matches('/');
    let root = base.strip_suffix("/backend-api").unwrap_or(base);
    let expected = format!("{root}/backend-api/codex-voice/live");
    let sideband_url = if codex_core::is_voice_backend_url(&expected) {
        if configured.is_some_and(|url| url != expected) {
            return Err("Voice Backend requires a matching ChatGPT gateway");
        }
        expected
    } else {
        // Local development can use different loopback ports for signaling and the sideband.
        let endpoint = configured.ok_or("Voice Backend is not configured on this host")?;
        let gateway = loopback_endpoint(root)?;
        let sideband_url = loopback_endpoint(endpoint)?;
        if gateway.path() != "/" || !sideband_url.path().ends_with("/live") {
            return Err("Voice Backend requires a loopback gateway and /live observer");
        }
        sideband_url.to_string()
    };
    Ok(LiveVoiceEndpoints {
        gateway: format!("{root}/realtime/v1"),
        sideband_url,
    })
}

fn validate_endpoint(
    origin: ConnectionOrigin,
    configured: Option<&str>,
) -> Result<String, &'static str> {
    if !matches!(
        origin,
        ConnectionOrigin::Stdio | ConnectionOrigin::InProcess
    ) {
        return Err("Voice Backend requires a local app-server connection");
    }
    let configured = configured.ok_or("Voice Backend is not configured on this host")?;
    if codex_core::is_voice_backend_url(configured) {
        return Ok(configured.to_owned());
    }
    loopback_endpoint(configured).map(|url| url.to_string())
}

fn loopback_endpoint(configured: &str) -> Result<Url, &'static str> {
    let url = Url::parse(configured).map_err(|_| "Invalid Voice Backend endpoint")?;
    let loopback = match url.host() {
        Some(Host::Domain("localhost")) => true,
        Some(Host::Ipv4(address)) => address.is_loopback(),
        Some(Host::Ipv6(address)) => address.is_loopback(),
        _ => false,
    };
    if !matches!(url.scheme(), "http" | "https")
        || !loopback
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(
            "Voice Backend requires a trusted ChatGPT observer URL or a loopback HTTP(S) endpoint",
        );
    }
    Ok(url)
}

#[cfg(test)]
#[path = "voice_backend_tests.rs"]
mod tests;
