use base64::Engine;
use codex_api::ApiError;
use codex_api::TransportError;
use codex_http_client::CodexHeaderMap;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ResponseDebugContext {
    pub request_id: Option<String>,
    pub cf_ray: Option<String>,
    pub auth_error: Option<String>,
    pub auth_error_code: Option<String>,
}

pub fn extract_response_debug_context(transport: &TransportError) -> ResponseDebugContext {
    match transport {
        TransportError::Http {
            headers: Some(headers),
            ..
        } => extract_response_debug_context_from_headers(CodexHeaderMap::from_http(headers)),
        _ => ResponseDebugContext::default(),
    }
}

pub fn extract_response_debug_context_from_headers(
    headers: &CodexHeaderMap,
) -> ResponseDebugContext {
    let auth_error_code = headers.encoded_error_json().and_then(|encoded| {
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .ok()?;
        let parsed = serde_json::from_slice::<serde_json::Value>(&decoded).ok()?;
        parsed
            .get("error")
            .and_then(|error| error.get("code"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
    });

    ResponseDebugContext {
        request_id: headers.preferred_request_id().map(str::to_owned),
        cf_ray: headers.cf_ray().map(str::to_owned),
        auth_error: headers.authorization_error().map(str::to_owned),
        auth_error_code,
    }
}

pub fn extract_response_debug_context_from_api_error(error: &ApiError) -> ResponseDebugContext {
    match error {
        ApiError::Transport(transport) => extract_response_debug_context(transport),
        _ => ResponseDebugContext::default(),
    }
}

pub fn telemetry_transport_error_message(error: &TransportError) -> String {
    match error {
        TransportError::Http { status, .. } => format!("http {}", status.as_u16()),
        TransportError::RetryLimit => "retry limit reached".to_string(),
        TransportError::ResponseTooLarge { .. } => "response body too large".to_string(),
        TransportError::Timeout => "timeout".to_string(),
        TransportError::Connection(err) => err.to_string(),
        TransportError::Network(err) => err.to_string(),
        TransportError::Build(err) => err.to_string(),
        TransportError::Policy(denied) => denied.to_string(),
    }
}

pub fn telemetry_api_error_message(error: &ApiError) -> String {
    match error {
        ApiError::Transport(transport) => telemetry_transport_error_message(transport),
        ApiError::Api { status, .. } => format!("api error {}", status.as_u16()),
        ApiError::Stream(err) => err.to_string(),
        ApiError::WebsocketMessageTooLarge => error.to_string(),
        ApiError::ContentFilter => {
            "Incomplete response returned, reason: content_filter".to_string()
        }
        ApiError::ResponseIncomplete(_) => "incomplete response".to_string(),
        ApiError::ContextWindowExceeded => "context window exceeded".to_string(),
        ApiError::SpendLimitExceeded(_) | ApiError::QuotaExceeded => "quota exceeded".to_string(),
        ApiError::UsageNotIncluded => "usage not included".to_string(),
        ApiError::SessionBudgetExceeded => "session budget exceeded".to_string(),
        ApiError::Retryable { .. } => "retryable error".to_string(),
        ApiError::RateLimitExceeded { .. } => "rate limit exceeded".to_string(),
        ApiError::RateLimit(_) => "rate limit".to_string(),
        ApiError::ModelNotFound { .. } => "model not found".to_string(),
        ApiError::AccessProgramNotEnabled { .. } => "access program not enabled".to_string(),
        ApiError::StrongSessionRequired { .. } => "stronger sign-in required".to_string(),
        ApiError::ContentPolicyViolation { .. } => "content policy violation".to_string(),
        ApiError::InvalidRequest { .. }
        | ApiError::InvalidAudioInput { .. }
        | ApiError::InvalidPrompt { .. } => "invalid request".to_string(),
        ApiError::CyberPolicy { .. } => "cyber policy".to_string(),
        ApiError::InferenceHookDenied { .. } => "inference hook denied".to_string(),
        ApiError::BioPolicy { .. } => "bio policy".to_string(),
        ApiError::MisalignmentPolicyViolation { .. } => "misalignment policy violation".to_string(),
        ApiError::ServerOverloaded { .. } => "server overloaded".to_string(),
        ApiError::PolicyCapacityUnavailable { .. } => {
            "policy-restricted capacity unavailable".to_string()
        }
        ApiError::FlexUnavailable => "flex capacity unavailable".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::ResponseDebugContext;
    use super::extract_response_debug_context;
    use super::extract_response_debug_context_from_headers;
    use super::telemetry_api_error_message;
    use super::telemetry_transport_error_message;
    use codex_api::ApiError;
    use codex_api::TransportError;
    use codex_http_client::CodexHeaderMap;
    use http::HeaderMap;
    use http::HeaderValue;
    use http::StatusCode;
    use pretty_assertions::assert_eq;

    #[test]
    fn extract_response_debug_context_decodes_identity_headers() {
        let mut headers = HeaderMap::new();
        headers.insert("x-request-id", HeaderValue::from_bytes(b"\xff").unwrap());
        headers.insert("x-oai-request-id", HeaderValue::from_static("req-auth"));
        headers.insert("cf-ray", HeaderValue::from_static("ray-auth"));
        headers.insert(
            "x-openai-authorization-error",
            HeaderValue::from_static("missing_authorization_header"),
        );
        headers.insert(
            "x-error-json",
            HeaderValue::from_static("eyJlcnJvciI6eyJjb2RlIjoidG9rZW5fZXhwaXJlZCJ9fQ=="),
        );

        let context = extract_response_debug_context(&TransportError::Http {
            retry_after: None,
            status: StatusCode::UNAUTHORIZED,
            url: Some("https://chatgpt.com/backend-api/codex/models".to_string()),
            headers: Some(headers),
            body: Some(r#"{"error":{"message":"plain text error"},"status":401}"#.to_string()),
        });

        assert_eq!(
            context,
            ResponseDebugContext {
                request_id: Some("req-auth".to_string()),
                cf_ray: Some("ray-auth".to_string()),
                auth_error: Some("missing_authorization_header".to_string()),
                auth_error_code: Some("token_expired".to_string()),
            }
        );
    }

    /// Azure can return only its own header on a failed request.
    #[test]
    fn azure_responses_expose_their_request_id_in_debug_context() {
        let mut headers = HeaderMap::new();
        headers.insert("x-ms-request-id", HeaderValue::from_static("azure-id"));
        assert_eq!(
            extract_response_debug_context_from_headers(CodexHeaderMap::from_http(&headers)),
            ResponseDebugContext {
                request_id: Some("azure-id".to_owned()),
                ..Default::default()
            }
        );
    }

    #[test]
    fn telemetry_error_messages_omit_upstream_bodies() {
        let transport = TransportError::Http {
            retry_after: None,
            status: StatusCode::UNAUTHORIZED,
            url: Some("https://chatgpt.com/backend-api/codex/responses".to_string()),
            headers: None,
            body: Some(r#"{"error":{"message":"secret token leaked"}}"#.to_string()),
        };

        assert_eq!(telemetry_transport_error_message(&transport), "http 401");
        assert_eq!(
            telemetry_api_error_message(&ApiError::Transport(transport)),
            "http 401"
        );
        assert_eq!(
            telemetry_api_error_message(&ApiError::RateLimitExceeded {
                message: "private upstream diagnostic".to_string(),
                retry_after: None,
            }),
            "rate limit exceeded"
        );
    }

    #[test]
    fn telemetry_error_messages_preserve_non_http_details() {
        let network = TransportError::Network("dns lookup failed".to_string());
        let build = TransportError::Build("invalid header value".to_string());
        let stream = ApiError::Stream("socket closed".to_string());

        assert_eq!(
            telemetry_transport_error_message(&network),
            "dns lookup failed"
        );
        assert_eq!(
            telemetry_transport_error_message(&build),
            "invalid header value"
        );
        assert_eq!(telemetry_api_error_message(&stream), "socket closed");
    }
}
