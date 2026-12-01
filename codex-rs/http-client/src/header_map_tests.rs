#![cfg(test)]

use super::*;
use http::HeaderValue;
use pretty_assertions::assert_eq;

/// Both diagnostic formats omit unreadable, sensitive and unrelated headers.
#[test]
fn summary_formats_only_available_ids() {
    let mut headers = HeaderMap::new();
    headers.insert("x-request-id", HeaderValue::from_bytes(b"\xff").unwrap());
    let mut sensitive = HeaderValue::from_static("secret");
    sensitive.set_sensitive(true);
    headers.insert("x-oai-request-id", sensitive);
    assert_eq!(
        CodexHeaderMap::from_http(&headers)
            .request_id_summary()
            .to_string(),
        "none"
    );

    headers.insert("x-ms-request-id", HeaderValue::from_static("ms"));
    headers.insert("cf-ray", HeaderValue::from_static("ray"));
    headers.insert("authorization", HeaderValue::from_static("bearer"));

    let headers = CodexHeaderMap::from(headers);
    let ids = headers.request_id_summary();
    assert_eq!(ids.to_string(), "x-ms-request-id: ms, cf-ray: ray");
    assert_eq!(
        format!("{ids:?}"),
        r#"{"x-ms-request-id": "ms", "cf-ray": "ray"}"#
    );
}

/// An empty primary ID must not hide a usable secondary ID.
#[test]
fn empty_request_id_falls_back_to_oai_request_id() {
    let mut headers = HeaderMap::new();
    headers.insert("x-request-id", HeaderValue::from_static(""));
    headers.insert("x-oai-request-id", HeaderValue::from_static("secondary"));

    let headers = CodexHeaderMap::from(headers);
    assert_eq!(headers.preferred_request_id(), Some("secondary"));
    assert_eq!(
        headers.request_id_summary().to_string(),
        "x-oai-request-id: secondary"
    );
}
