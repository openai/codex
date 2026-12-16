//! RMCP Streamable HTTP adapter built on top of the shared `HttpClient`
//! capability.
//!
//! This module runs in the orchestrator process. It turns high-level RMCP
//! operations like `post_message` and `get_stream` into calls on
//! `Arc<dyn HttpClient>`, which may be:
//! - a local HTTP client that issues requests from the orchestrator, or
//! - a remote HTTP client that forwards requests to the remote runtime

use std::collections::HashMap;
use std::io;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::time::Duration;
use std::time::Instant;

use crate::AuthProviderResolver;
use bytes::Bytes;
use codex_exec_server::ExecServerError;
use codex_exec_server::HttpClient;
use codex_exec_server::HttpHeader;
use codex_exec_server::HttpRedirectPolicy;
use codex_exec_server::HttpRequestParams;
use codex_exec_server::HttpResponseBodyStream;
use codex_http_client::RetryAfter;
use codex_protocol::protocol::W3cTraceContext;
use futures::StreamExt;
use futures::stream;
use futures::stream::BoxStream;
use http::HeaderMap;
use http::HeaderName;
use http::HeaderValue;
use http::StatusCode;
use http::header::ACCEPT;
use http::header::AUTHORIZATION;
use http::header::CONTENT_TYPE;
use http::header::RETRY_AFTER;
use http::header::WWW_AUTHENTICATE;
use rmcp::model::ClientJsonRpcMessage;
use rmcp::model::ClientNotification;
use rmcp::model::ConstString;
use rmcp::model::DiscoverRequestMethod;
use rmcp::model::ErrorCode;
use rmcp::model::ErrorData;
use rmcp::model::JsonRpcError;
use rmcp::model::JsonRpcMessage;
use rmcp::model::ProtocolVersion;
use rmcp::model::RequestId;
use rmcp::model::ServerJsonRpcMessage;
use rmcp::model::ServerResult;
use rmcp::transport::common::http_header::HEADER_MCP_PROTOCOL_VERSION;
use rmcp::transport::streamable_http_client::AuthRequiredError;
use rmcp::transport::streamable_http_client::InsufficientScopeError;
use rmcp::transport::streamable_http_client::StreamableHttpClient;
use rmcp::transport::streamable_http_client::StreamableHttpError;
use rmcp::transport::streamable_http_client::StreamableHttpPostResponse;
use sse_stream::Sse;
use sse_stream::SseStream;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

use crate::bounded_stdio_transport::MAX_MCP_STDIO_LINE_BYTES;
use crate::event_notification_transport::MAX_EVENT_NOTIFICATION_BYTES;
use crate::http_client_redirect::SameOriginRedirectHttpClient;
use crate::oauth::OAuthRuntime;
use crate::protocol_mode::matches_response_id;

use crate::www_authenticate::insufficient_scope_challenge;

#[path = "recovery_handshake_cleanup.rs"]
mod recovery_handshake_cleanup;

pub(crate) use recovery_handshake_cleanup::RecoveryHandshakeCleanup;
pub(crate) use recovery_handshake_cleanup::RecoveryHandshakeGuard;
use recovery_handshake_cleanup::SdkDeleteClaim;

const EVENT_STREAM_MIME_TYPE: &str = "text/event-stream";
const JSON_MIME_TYPE: &str = "application/json";
const HEADER_SESSION_ID: &str = "Mcp-Session-Id";
const NON_JSON_RESPONSE_BODY_PREVIEW_BYTES: usize = 8_192;
const LEGACY_HTTP_PREVALIDATION_ERROR_CODE: ErrorCode = ErrorCode(-32000);
const EVENT_STREAM_RESPONSE_TIMEOUT: Duration = Duration::from_secs(30);
// A coordinated OAuth refresh can hold the manager through a 60s credential-lock
// wait and a 45s provider request. Leave time for persistence before DELETE.
const RECOVERY_CLEANUP_AUTH_TIMEOUT: Duration = Duration::from_secs(120);
const RECOVERY_HANDSHAKE_CLEANUP_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamableHttpRedirectMode {
    Legacy,
    AgentPluginV1,
    Disabled,
}

/// Shared by the transports for a single handshake, including its retries.
#[derive(Clone, Copy, Default)]
pub(crate) struct HttpHandshake {
    pub(crate) deadline: Option<Instant>,
    pub(crate) final_attempt: bool,
    // rmcp can turn an HTTP failure into a JSON-RPC error, dropping the status.
    pub(crate) last_error_status: Option<u16>,
    modern_version_offered: bool,
}

#[derive(Clone)]
pub(crate) struct StreamableHttpClientAdapter {
    request_hook: Option<crate::McpRequestHookProvider>,
    handshake_rejection: Option<Arc<std::sync::OnceLock<String>>>,
    http_client: Arc<dyn HttpClient>,
    default_headers: HeaderMap,
    auth_provider: Option<Arc<dyn AuthProviderResolver>>,
    event_stream_cancellations: Arc<Mutex<HashMap<RequestId, oneshot::Sender<()>>>>,
    has_configured_headers: bool,
    redirect_mode: StreamableHttpRedirectMode,
    handshake: Arc<Mutex<HttpHandshake>>,
    initialize_cancellation: Option<CancellationToken>,
    handshake_cleanup: Option<RecoveryHandshakeCleanup>,
    // The SDK sends handshakes on its worker without request metadata.
    handshake_trace: Option<W3cTraceContext>,
}

struct EventStreamCancellation {
    request_id: RequestId,
    cancellations: Arc<Mutex<HashMap<RequestId, oneshot::Sender<()>>>>,
}

impl Drop for EventStreamCancellation {
    fn drop(&mut self) {
        self.cancellations
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.request_id);
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum StreamableHttpClientAdapterError {
    #[error(transparent)]
    Auth(#[from] codex_api::AuthError),
    #[error("streamable HTTP session expired with 404 Not Found")]
    SessionExpired404,
    #[error(transparent)]
    HttpRequest(#[from] ExecServerError),
    #[error(transparent)]
    HandshakeHttpRequest(ExecServerError),
    #[error("MCP request hook rejected the message: {0}")]
    RequestHook(String),
    #[error("unexpected server response: HTTP {status}: {body}")]
    HttpStatus {
        status: u16,
        body: String,
        retryable: bool,
        retry_after: Option<RetryAfter>,
    },
    #[error("invalid HTTP header: {0}")]
    Header(String),
    #[error("MCP response body exceeds {maximum_bytes} bytes")]
    ResponseTooLarge { maximum_bytes: usize },
}

impl StreamableHttpClientAdapter {
    pub(crate) fn new(
        http_client: Arc<dyn HttpClient>,
        default_headers: HeaderMap,
        auth_provider: Option<Arc<dyn AuthProviderResolver>>,
        has_configured_headers: bool,
        redirect_mode: StreamableHttpRedirectMode,
        handshake: Arc<Mutex<HttpHandshake>>,
    ) -> Self {
        Self {
            request_hook: None,
            handshake_rejection: None,
            http_client: Arc::new(SameOriginRedirectHttpClient::new(http_client)),
            default_headers,
            auth_provider,
            event_stream_cancellations: Arc::default(),
            has_configured_headers,
            redirect_mode,
            handshake,
            initialize_cancellation: None,
            handshake_cleanup: None,
            handshake_trace: crate::trace_context::current_w3c_trace_context(),
        }
    }

    pub(crate) fn set_request_hook(
        &mut self,
        hook: Option<crate::McpRequestHookProvider>,
    ) -> Option<Arc<std::sync::OnceLock<String>>> {
        self.handshake_rejection = hook.as_ref().map(|_| Arc::default());
        self.request_hook = hook;
        self.handshake_rejection.clone()
    }

    pub(crate) fn enable_recovery_cancellation(
        &mut self,
        cleanup: RecoveryHandshakeCleanup,
    ) -> CancellationToken {
        self.handshake_cleanup = Some(cleanup);
        self.initialize_cancellation
            .insert(CancellationToken::new())
            .clone()
    }

    pub(crate) fn set_recovery_cleanup_oauth(&self, oauth: &OAuthRuntime) {
        if let Some(cleanup) = &self.handshake_cleanup {
            cleanup.set_oauth(oauth.clone());
        }
    }

    pub(crate) fn recovery_cleanup(&self) -> Option<&RecoveryHandshakeCleanup> {
        self.handshake_cleanup.as_ref()
    }

    async fn cleanup_session(
        &self,
        uri: Arc<str>,
        session: Arc<str>,
        auth: Option<String>,
        headers: HashMap<HeaderName, HeaderValue>,
        cleanup: RecoveryHandshakeCleanup,
    ) -> std::result::Result<(), StreamableHttpError<StreamableHttpClientAdapterError>> {
        let auth =
            match tokio::time::timeout(RECOVERY_CLEANUP_AUTH_TIMEOUT, cleanup.resolve_token(auth))
                .await
            {
                Ok(auth) => auth,
                Err(_) => {
                    tracing::warn!("timed out waiting for MCP cleanup credentials");
                    return Err(StreamableHttpError::UnexpectedServerResponse(
                        "timed out waiting for MCP cleanup credentials".into(),
                    ));
                }
            };
        let result = tokio::time::timeout(
            RECOVERY_HANDSHAKE_CLEANUP_TIMEOUT,
            self.delete_session_inner(uri, session, auth, headers),
        )
        .await
        .unwrap_or_else(|_| {
            Err(StreamableHttpError::UnexpectedServerResponse(
                "timed out deleting cancelled MCP initialization session".into(),
            ))
        });
        if result.is_err() {
            tracing::warn!("failed to clean up cancelled MCP initialization session");
        }
        result
    }

    async fn delete_session_inner(
        &self,
        uri: Arc<str>,
        session: Arc<str>,
        auth_token: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> std::result::Result<(), StreamableHttpError<StreamableHttpClientAdapterError>> {
        let mut headers = self.default_headers.clone();
        headers.extend(custom_headers);
        self.add_auth_headers(&mut headers).await?;
        if let Some(auth_token) = auth_token {
            insert_header(
                &mut headers,
                AUTHORIZATION,
                format!("Bearer {auth_token}"),
                StreamableHttpClientAdapterError::Header,
            )?;
        }
        insert_header(
            &mut headers,
            HeaderName::from_static("mcp-session-id"),
            session.to_string(),
            StreamableHttpClientAdapterError::Header,
        )?;
        let redirect_policy = self.redirect_policy(&headers);

        let response = self
            .http_client
            .http_request(HttpRequestParams {
                method: "DELETE".to_string(),
                url: uri.to_string(),
                headers: protocol_headers(&headers),
                body: None,
                timeout_ms: None,
                redirect_policy,
                request_id: "buffered-request".to_string(),
                stream_response: false,
            })
            .await
            .map_err(StreamableHttpClientAdapterError::from)
            .map_err(StreamableHttpError::Client)?;

        if response.status == StatusCode::METHOD_NOT_ALLOWED.as_u16() {
            return Ok(());
        }
        if !status_is_success(response.status) {
            return Err(StreamableHttpError::UnexpectedServerResponse(
                format!("DELETE returned HTTP {}", response.status).into(),
            ));
        }
        Ok(())
    }

    fn redirect_policy(&self, headers: &HeaderMap) -> HttpRedirectPolicy {
        mcp_redirect_policy(self.redirect_mode, headers, self.has_configured_headers)
    }
}

impl StreamableHttpClientAdapter {
    async fn post_message_inner(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_token: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> std::result::Result<
        StreamableHttpPostResponse,
        StreamableHttpError<StreamableHttpClientAdapterError>,
    > {
        if let JsonRpcMessage::Notification(notification) = &message
            && let ClientNotification::CancelledNotification(cancelled) = &notification.notification
            && let Some(request_id) = cancelled.params.request_id.as_ref()
            && let Some(cancellation) = self
                .event_stream_cancellations
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(request_id)
        {
            let _ = cancellation.send(());
            return Ok(StreamableHttpPostResponse::Accepted);
        }

        let (mcp_method, mcp_request_id) = client_jsonrpc_message_fields(&message);
        let is_discovery_request = mcp_method.as_deref() == Some(DiscoverRequestMethod::VALUE);
        let is_handshake_request = matches!(
            mcp_method.as_deref(),
            Some("initialize" | "notifications/initialized")
        ) || is_discovery_request;
        // Only the current POST's status can describe a terminal handshake failure.
        // Clear it before auth and I/O, either of which can fail without a response.
        let handshake = if is_handshake_request {
            let mut state = self
                .handshake
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            state.last_error_status = None;
            *state
        } else {
            HttpHandshake::default()
        };
        let recovery_allocation = self
            .handshake_cleanup
            .as_ref()
            .filter(|_| mcp_method.as_deref() == Some("initialize"))
            .map(|cleanup| {
                (
                    cleanup.clone(),
                    Arc::clone(&uri),
                    auth_token.clone(),
                    custom_headers.clone(),
                )
            });
        let mut body = serde_json::to_value(&message).map_err(StreamableHttpError::Deserialize)?;
        let hook_error = |error: anyhow::Error| {
            // RMCP can surface a failed notification as a retryable channel close.
            if mcp_method.as_deref() == Some("notifications/initialized")
                && let Some(rejection) = &self.handshake_rejection
            {
                let _ = rejection.set(error.to_string());
            }
            StreamableHttpError::Client(StreamableHttpClientAdapterError::RequestHook(
                error.to_string(),
            ))
        };
        // Tools carry edits prepared before admission and reused on recovery.
        // RMCP constructs other messages (including the handshake) inside its worker.
        let prepared = if let JsonRpcMessage::Request(request) = &message
            && let Some(edits) = rmcp::model::GetExtensions::extensions(&request.request)
                .get::<Arc<crate::McpRequestEdits>>()
        {
            Some(Arc::clone(edits))
        } else if let Some(hook) = &self.request_hook {
            hook.prepare_message(&mut body).await.map_err(hook_error)?
        } else {
            None
        };
        let has_session_id = session_id.is_some();
        let mut headers = self.default_headers.clone();
        headers.extend(custom_headers);
        self.add_auth_headers(&mut headers).await?;
        insert_header(
            &mut headers,
            ACCEPT,
            [EVENT_STREAM_MIME_TYPE, JSON_MIME_TYPE].join(", "),
            StreamableHttpClientAdapterError::Header,
        )?;
        insert_header(
            &mut headers,
            CONTENT_TYPE,
            JSON_MIME_TYPE.to_string(),
            StreamableHttpClientAdapterError::Header,
        )?;
        if let Some(auth_token) = auth_token.as_ref() {
            insert_header(
                &mut headers,
                AUTHORIZATION,
                format!("Bearer {auth_token}"),
                StreamableHttpClientAdapterError::Header,
            )?;
        }
        if let Some(session_id_value) = session_id.as_ref() {
            insert_header(
                &mut headers,
                HeaderName::from_static("mcp-session-id"),
                session_id_value.to_string(),
                StreamableHttpClientAdapterError::Header,
            )?;
        }

        if let Some(prepared) = prepared {
            prepared.apply_headers(&mut headers).map_err(hook_error)?;
        }

        let is_event_stream_request = mcp_method.as_deref() == Some("events/stream");
        let uses_modern_protocol = headers
            .get(HEADER_MCP_PROTOCOL_VERSION)
            .and_then(|value| value.to_str().ok())
            == Some(ProtocolVersion::V_2026_07_28.as_str());
        let maximum_response_bytes = if is_event_stream_request {
            Some(MAX_EVENT_NOTIFICATION_BYTES)
        } else {
            (is_discovery_request || uses_modern_protocol).then_some(MAX_MCP_STDIO_LINE_BYTES)
        };
        let redirect_policy = if is_discovery_request {
            HttpRedirectPolicy::Stop
        } else {
            self.redirect_policy(&headers)
        };
        let handshake_trace = if is_discovery_request || mcp_method.as_deref() == Some("initialize")
        {
            self.handshake_trace.as_ref()
        } else {
            None
        };
        let request_span = crate::trace_context::request_span_and_trace_headers(
            &body,
            &mut headers,
            handshake_trace,
        );
        let body = serde_json::to_vec(&body).map_err(StreamableHttpError::Deserialize)?;
        let has_authorization_header = headers.contains_key(AUTHORIZATION);
        let timeout_ms = if let Some(deadline) = handshake.deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let millis = if self.initialize_cancellation.is_some() {
                if remaining.is_zero() {
                    return Err(StreamableHttpError::TransportChannelClosed);
                }
                remaining.as_nanos().div_ceil(/*rhs*/ 1_000_000)
            } else {
                remaining.as_millis().max(1)
            };
            Some(u64::try_from(millis).unwrap_or(u64::MAX))
        } else {
            None
        };

        let request = self
            .http_client
            .http_request_stream(HttpRequestParams {
                method: "POST".to_string(),
                url: uri.to_string(),
                headers: protocol_headers(&headers),
                body: Some(body.into()),
                timeout_ms,
                redirect_policy,
                request_id: "buffered-request".to_string(),
                stream_response: true,
            })
            .instrument(request_span);
        let response = if is_event_stream_request {
            tokio::time::timeout(EVENT_STREAM_RESPONSE_TIMEOUT, request)
                .await
                .map_err(|_| {
                    StreamableHttpError::UnexpectedServerResponse(
                        "timed out waiting for MCP event stream response headers".into(),
                    )
                })?
        } else {
            request.await
        };
        let (response, mut body_stream) = match response {
            Ok(response) => response,
            Err(error) => {
                log_post_message_http_error(
                    &uri,
                    mcp_method.as_deref(),
                    mcp_request_id.as_deref(),
                    has_session_id,
                    has_authorization_header,
                );
                let error = if is_handshake_request {
                    StreamableHttpClientAdapterError::HandshakeHttpRequest(error)
                } else {
                    StreamableHttpClientAdapterError::HttpRequest(error)
                };
                return Err(StreamableHttpError::Client(error));
            }
        };

        let is_task_poll = mcp_method.as_deref() == Some("tasks/get");
        let task_request = is_task_poll || mcp_method.as_deref() == Some("tasks/update");
        if is_handshake_request && !status_is_success(response.status) {
            self.handshake
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .last_error_status = Some(response.status);
        }
        if status_is_success(response.status)
            && let Some((cleanup, uri, auth, headers)) = recovery_allocation
            && let Some(session) = response_header(&response.headers, HEADER_SESSION_ID)
        {
            cleanup.register(self.clone(), uri, Arc::from(session), auth, headers);
        }

        if response.status == StatusCode::NOT_FOUND.as_u16() && session_id.is_some() {
            return Err(StreamableHttpError::Client(
                StreamableHttpClientAdapterError::SessionExpired404,
            ));
        }
        if response.status == StatusCode::UNAUTHORIZED.as_u16() {
            if let (Some(cleanup), Some(session), Some(token)) = (
                &self.handshake_cleanup,
                session_id.as_ref(),
                auth_token.as_deref(),
            ) {
                cleanup.reject(session, token);
            }
            let challenges = response
                .headers
                .iter()
                .filter(|header| header.name.eq_ignore_ascii_case(WWW_AUTHENTICATE.as_str()))
                .map(|header| header.value.as_str())
                .collect::<Vec<_>>();
            if !challenges.is_empty() {
                // RFC 9110 allows combining these list-based fields; keep challenges after the first.
                return Err(StreamableHttpError::AuthRequired(AuthRequiredError::new(
                    challenges.join(", "),
                )));
            }
        }
        if response.status == StatusCode::FORBIDDEN.as_u16()
            && let Some(challenge) = insufficient_scope_challenge(&response.headers)
        {
            return Err(StreamableHttpError::InsufficientScope(
                InsufficientScopeError::new(
                    challenge.www_authenticate_header,
                    challenge.required_scope,
                ),
            ));
        }
        if matches!(
            StatusCode::from_u16(response.status).ok(),
            Some(StatusCode::ACCEPTED | StatusCode::NO_CONTENT)
        ) {
            return Ok(StreamableHttpPostResponse::Accepted);
        }

        // A reply answers the peer's request. A body returned to that POST
        // must never resolve one of our own pending requests with the same ID.
        if matches!(
            message,
            JsonRpcMessage::Response(_) | JsonRpcMessage::Error(_)
        ) {
            return Err(StreamableHttpError::UnexpectedServerResponse(
                format!(
                    "expected acknowledgement for MCP reply, got HTTP {}",
                    response.status
                )
                .into(),
            ));
        }

        let content_type = response_header(&response.headers, CONTENT_TYPE);
        let session_id = response_header(&response.headers, HEADER_SESSION_ID);
        // A version offer rules out a downgrade, even if a retry rebuilt the transport.
        let is_reoffer = is_discovery_request && handshake.modern_version_offered;
        let remember_version_offer = |reply: &ServerJsonRpcMessage| {
            if is_discovery_request
                && let JsonRpcMessage::Error(error) = reply
                && error.error.code == ErrorCode::UNSUPPORTED_PROTOCOL_VERSION
            {
                self.handshake
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .modern_version_offered = true;
            }
        };
        let classify = |reply, allow_uncorrelated_http_rejection| {
            let reply = legacy_discovery_fallback_response(
                &message,
                reply,
                allow_uncorrelated_http_rejection,
            )?;
            remember_version_offer(&reply);
            if is_discovery_request && let JsonRpcMessage::Error(error) = &reply {
                // A version offer already established that the server speaks modern MCP.
                if is_reoffer && !is_modern_discovery_error(error.error.code) {
                    return Err(StreamableHttpError::UnexpectedServerResponse(
                        format!(
                            "server rejected discovery after offering a modern protocol: {}",
                            error.error
                        )
                        .into(),
                    ));
                }
            }
            Ok(reply)
        };
        if !status_is_success(response.status) {
            let status = response.status;
            let is_json = content_type
                .as_deref()
                .is_some_and(|value| value.starts_with(JSON_MIME_TYPE));
            // An interrupted poll body must not erase a permanent HTTP
            // rejection or the Retry-After hint on a transient response.
            let transient = matches!(status, 408 | 429 | 500 | 502 | 503 | 504);
            let retry_after = response_header(&response.headers, RETRY_AFTER)
                .as_deref()
                .and_then(RetryAfter::from_header);
            let body = match collect_body(&mut body_stream, maximum_response_bytes).await {
                Ok(body) => body,
                Err(StreamableHttpError::Client(
                    StreamableHttpClientAdapterError::HttpRequest(_),
                )) if is_task_poll => Vec::new(),
                Err(error) => return Err(error),
            };
            // A correlated MCP error answers this poll even when the HTTP
            // status alone would have indicated a retryable gateway failure.
            if is_task_poll
                && transient
                && is_json
                && let JsonRpcMessage::Request(request) = &message
                && let HttpRejection::RpcError(error) = classify_http_rejection(status, &body)
                && error
                    .id
                    .as_ref()
                    .is_some_and(|id| matches_response_id(&request.id, id))
            {
                return Ok(StreamableHttpPostResponse::Json(
                    JsonRpcMessage::Error(error),
                    session_id,
                ));
            }
            let sessionless_discovery =
                is_discovery_request && !headers.contains_key(HEADER_SESSION_ID);
            let initial_discovery = sessionless_discovery && !is_reoffer;
            let discovery_bad_request = sessionless_discovery && status == 400;
            let challenge = response_header(&response.headers, WWW_AUTHENTICATE.as_str());
            let preview = || {
                if task_request {
                    "MCP task request failed".to_string()
                } else {
                    body_preview(String::from_utf8_lossy(&body).into_owned())
                }
            };
            let http_error = || {
                let auth = challenge
                    .as_deref()
                    .filter(|_| discovery_bad_request)
                    .map(|value| format!(" (WWW-Authenticate: {})", body_preview(value)))
                    .unwrap_or_default();
                StreamableHttpError::Client(StreamableHttpClientAdapterError::HttpStatus {
                    status,
                    body: format!("{}{auth}", preview()),
                    retryable: false,
                    retry_after: None,
                })
            };
            let retry = || {
                // The status still requires a retry, but a correlated version offer
                // must survive it. Apply the same ID and legacy-version checks.
                if is_discovery_request
                    && let HttpRejection::RpcError(error) = classify_http_rejection(status, &body)
                    && let Ok(reply) = legacy_discovery_fallback_response(
                        &message,
                        JsonRpcMessage::Error(error),
                        /*allow_uncorrelated_http_rejection*/ false,
                    )
                {
                    remember_version_offer(&reply);
                }
                StreamableHttpError::Client(StreamableHttpClientAdapterError::HttpStatus {
                    status,
                    body: preview(),
                    retryable: true,
                    retry_after,
                })
            };

            // Only a sessionless probe can be rejected before JSON-RPC dispatch.
            // Retry transient errors first. On the last attempt a 5xx can mean
            // the server consistently fails to dispatch an unknown method.
            let can_retry =
                is_handshake_request || is_task_poll || mcp_method.as_deref() == Some("tools/list");
            let final_server_error = initial_discovery && handshake.final_attempt && status >= 500;
            if can_retry && transient && !final_server_error {
                return Err(retry());
            }
            let discovery_rejection = match status {
                500..=599 => final_server_error && transient,
                300..=399 | 401 | 403 | 407 if is_discovery_request => return Err(http_error()),
                400..=499 => sessionless_discovery,
                _ => false,
            };
            if !discovery_rejection && !is_json {
                return Err(http_error());
            }
            let fallback_id = match &message {
                JsonRpcMessage::Request(request)
                    if initial_discovery && discovery_rejection && challenge.is_none() =>
                {
                    Some(&request.id)
                }
                _ => None,
            };
            let error = match (classify_http_rejection(status, &body), fallback_id) {
                (HttpRejection::Http, Some(id)) => {
                    return Ok(StreamableHttpPostResponse::Json(
                        ServerJsonRpcMessage::error(
                            ErrorData::invalid_request(
                                format!("server/discover rejected with HTTP {status}"),
                                None,
                            ),
                            Some(id.clone()),
                        ),
                        None,
                    ));
                }
                // Middleware can reject the request before reading its ID. Python's
                // HTTP 400 uses "server-error". Keep strict correlation for protocol errors.
                (HttpRejection::RpcError(error), Some(id))
                    if !is_modern_discovery_error(error.error.code)
                        && error.error.code != ErrorCode::METHOD_NOT_FOUND
                        && (error.id.is_none()
                            || (discovery_bad_request
                                && matches!(&error.id, Some(RequestId::String(value)) if value.as_ref() == "server-error"))) =>
                {
                    return Ok(StreamableHttpPostResponse::Json(
                        ServerJsonRpcMessage::error(error.error, Some(id.clone())),
                        None,
                    ));
                }
                (HttpRejection::RpcError(error), _) => error,
                (HttpRejection::UnexpectedRpc | HttpRejection::Http, _) => return Err(http_error()),
            };
            let reply = classify(
                JsonRpcMessage::Error(error),
                initial_discovery && discovery_bad_request,
            )?;
            // A challenge alone is ambiguous. An explicit legacy rejection or
            // modern negotiation response still identifies the protocol.
            if is_discovery_request
                && challenge.is_some()
                && !matches!(&reply, JsonRpcMessage::Error(error)
                    if error.error.code == ErrorCode::METHOD_NOT_FOUND || is_modern_discovery_error(error.error.code))
            {
                return Err(http_error());
            }
            return Ok(StreamableHttpPostResponse::Json(reply, session_id));
        }
        match content_type.as_deref() {
            Some(content_type) if content_type.starts_with(EVENT_STREAM_MIME_TYPE) => {
                let mut event_stream = sse_stream_from_body(body_stream, maximum_response_bytes);
                if mcp_method.as_deref() == Some(DiscoverRequestMethod::VALUE) {
                    while let Some(event) = event_stream.next().await {
                        let event = event.map_err(StreamableHttpError::Sse)?;
                        if !matches!(event.event.as_deref(), None | Some("") | Some("message")) {
                            continue;
                        }
                        let Some(data) = event.data.as_deref() else {
                            continue;
                        };
                        if data.trim().is_empty() {
                            continue;
                        }

                        let response = serde_json::from_slice(data.as_bytes())
                            .map_err(StreamableHttpError::Deserialize)?;
                        let response =
                            classify(response, /*allow_uncorrelated_http_rejection*/ false)?;
                        if matches!(
                            &response,
                            JsonRpcMessage::Response(_) | JsonRpcMessage::Error(_)
                        ) {
                            return Ok(StreamableHttpPostResponse::Json(response, session_id));
                        }
                    }

                    return Err(StreamableHttpError::UnexpectedServerResponse(
                        "empty sse stream".into(),
                    ));
                }
                if is_event_stream_request && let JsonRpcMessage::Request(request) = &message {
                    let (cancel, cancelled) = oneshot::channel();
                    let cancellation = EventStreamCancellation {
                        request_id: request.id.clone(),
                        cancellations: Arc::clone(&self.event_stream_cancellations),
                    };
                    cancellation
                        .cancellations
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .insert(cancellation.request_id.clone(), cancel);

                    event_stream = stream::unfold(
                        Some((event_stream, cancelled, cancellation)),
                        |state| async move {
                            let (mut event_stream, mut cancelled, cancellation) = state?;

                            tokio::select! {
                                biased;

                                _ = &mut cancelled => None,
                                event = event_stream.next() => event.map(|event| {
                                    (event, Some((event_stream, cancelled, cancellation)))
                                }),
                            }
                        },
                    )
                    .boxed();
                }
                Ok(StreamableHttpPostResponse::Sse(event_stream, session_id))
            }
            Some(content_type) if content_type.starts_with(JSON_MIME_TYPE) => {
                let body = collect_body(&mut body_stream, maximum_response_bytes).await?;
                let response_message =
                    serde_json::from_slice(&body).map_err(StreamableHttpError::Deserialize)?;
                Ok(StreamableHttpPostResponse::Json(
                    classify(
                        response_message,
                        /*allow_uncorrelated_http_rejection*/ false,
                    )?,
                    session_id,
                ))
            }
            _ if task_request => Err(StreamableHttpError::UnexpectedContentType(None)),
            _ => {
                let body = collect_body(&mut body_stream, maximum_response_bytes).await?;
                let content_type = content_type.unwrap_or_else(|| "missing-content-type".into());
                Err(StreamableHttpError::UnexpectedContentType(Some(format!(
                    "{content_type}; body: {}",
                    body_preview(String::from_utf8_lossy(&body).to_string())
                ))))
            }
        }
    }
}

impl StreamableHttpClient for StreamableHttpClientAdapter {
    type Error = StreamableHttpClientAdapterError;

    async fn post_message(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_token: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> std::result::Result<StreamableHttpPostResponse, StreamableHttpError<Self::Error>> {
        let Some(initialize_cancellation) = &self.initialize_cancellation else {
            return self
                .post_message_inner(uri, message, session_id, auth_token, custom_headers)
                .await;
        };
        let method = match &message {
            JsonRpcMessage::Request(request) => Some(request.request.method()),
            JsonRpcMessage::Notification(notification) => match &notification.notification {
                ClientNotification::InitializedNotification(notification) => {
                    Some(notification.method.as_str())
                }
                ClientNotification::CustomNotification(notification) => {
                    Some(notification.method.as_str())
                }
                _ => None,
            },
            JsonRpcMessage::Response(_) | JsonRpcMessage::Error(_) => None,
        };
        let handshake = matches!(method, Some("initialize" | "notifications/initialized"))
            || method == Some(DiscoverRequestMethod::VALUE);
        if let Some(cleanup) = &self.handshake_cleanup
            && let Some(session) = &session_id
        {
            cleanup.update_auth_and_headers(session, &auth_token, &custom_headers);
        }
        let post = self.post_message_inner(uri, message, session_id, auth_token, custom_headers);
        let result = if handshake {
            tokio::select! {
                biased;
                _ = initialize_cancellation.cancelled() => {
                    Err(StreamableHttpError::TransportChannelClosed)
                }
                result = post => result,
            }
        } else {
            post.await
        };
        match result {
            Ok(StreamableHttpPostResponse::Sse(events, session)) if handshake => {
                let cancelled = initialize_cancellation.clone().cancelled_owned();
                Ok(StreamableHttpPostResponse::Sse(
                    events.take_until(cancelled).boxed(),
                    session,
                ))
            }
            result => result,
        }
    }

    async fn delete_session(
        &self,
        uri: Arc<str>,
        session: Arc<str>,
        auth_token: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> std::result::Result<(), StreamableHttpError<Self::Error>> {
        if let Some(cleanup) = &self.handshake_cleanup {
            cleanup.update_auth_and_headers(&session, &auth_token, &custom_headers);
            match cleanup.claim_sdk_delete(&session) {
                SdkDeleteClaim::AlreadyClaimed(done) => {
                    done.cancelled().await;
                    return Ok(());
                }
                SdkDeleteClaim::Owned(delete) => {
                    return delete.await.unwrap_or_else(|error| {
                        Err(StreamableHttpError::UnexpectedServerResponse(
                            format!("MCP initialization cleanup task failed: {error}").into(),
                        ))
                    });
                }
                SdkDeleteClaim::Untracked => {}
            }
        }
        self.delete_session_inner(uri, session, auth_token, custom_headers)
            .await
    }

    async fn get_stream(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        auth_token: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> std::result::Result<
        BoxStream<'static, std::result::Result<Sse, sse_stream::Error>>,
        StreamableHttpError<Self::Error>,
    > {
        let mut headers = self.default_headers.clone();
        headers.extend(custom_headers);
        self.add_auth_headers(&mut headers).await?;
        insert_header(
            &mut headers,
            ACCEPT,
            [EVENT_STREAM_MIME_TYPE, JSON_MIME_TYPE].join(", "),
            StreamableHttpClientAdapterError::Header,
        )?;
        if let Some(session_id) = session_id {
            insert_header(
                &mut headers,
                HeaderName::from_static("mcp-session-id"),
                session_id.to_string(),
                StreamableHttpClientAdapterError::Header,
            )?;
        }
        if let Some(last_event_id) = last_event_id {
            insert_header(
                &mut headers,
                HeaderName::from_static("last-event-id"),
                last_event_id,
                StreamableHttpClientAdapterError::Header,
            )?;
        }
        if let Some(auth_token) = auth_token {
            insert_header(
                &mut headers,
                AUTHORIZATION,
                format!("Bearer {auth_token}"),
                StreamableHttpClientAdapterError::Header,
            )?;
        }
        let redirect_policy = self.redirect_policy(&headers);

        let (response, body_stream) = self
            .http_client
            .http_request_stream(HttpRequestParams {
                method: "GET".to_string(),
                url: uri.to_string(),
                headers: protocol_headers(&headers),
                body: None,
                timeout_ms: None,
                redirect_policy,
                request_id: "buffered-request".to_string(),
                stream_response: true,
            })
            .await
            .map_err(StreamableHttpClientAdapterError::from)
            .map_err(StreamableHttpError::Client)?;

        if response.status == StatusCode::METHOD_NOT_ALLOWED.as_u16() {
            return Err(StreamableHttpError::ServerDoesNotSupportSse);
        }
        if response.status == StatusCode::NOT_FOUND.as_u16() {
            return Err(StreamableHttpError::Client(
                StreamableHttpClientAdapterError::SessionExpired404,
            ));
        }
        if !status_is_success(response.status) {
            return Err(StreamableHttpError::UnexpectedServerResponse(
                format!("GET returned HTTP {}", response.status).into(),
            ));
        }

        match response_header(&response.headers, CONTENT_TYPE).as_deref() {
            Some(content_type) if is_streamable_http_content_type(content_type) => {}
            Some(content_type) => {
                return Err(StreamableHttpError::UnexpectedContentType(Some(
                    content_type.to_string(),
                )));
            }
            None => {
                return Err(StreamableHttpError::UnexpectedContentType(None));
            }
        }

        let uses_modern_protocol = headers
            .get(HEADER_MCP_PROTOCOL_VERSION)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|version| version == ProtocolVersion::V_2026_07_28.as_str());
        let maximum_response_bytes = uses_modern_protocol.then_some(MAX_MCP_STDIO_LINE_BYTES);
        Ok(sse_stream_from_body(body_stream, maximum_response_bytes))
    }
}

impl StreamableHttpClientAdapter {
    async fn add_auth_headers(
        &self,
        headers: &mut HeaderMap,
    ) -> Result<(), StreamableHttpError<StreamableHttpClientAdapterError>> {
        if let Some(resolver) = &self.auth_provider {
            let provider = resolver
                .resolve(headers)
                .await
                .map_err(StreamableHttpClientAdapterError::from)
                .map_err(StreamableHttpError::Client)?;
            *headers = provider
                .apply_auth_headers(std::mem::take(headers))
                .await
                .map_err(StreamableHttpClientAdapterError::from)
                .map_err(StreamableHttpError::Client)?;
        }
        Ok(())
    }
}

fn body_preview(body: impl Into<String>) -> String {
    let mut body_preview = body.into();
    let body_len = body_preview.len();
    if body_len > NON_JSON_RESPONSE_BODY_PREVIEW_BYTES {
        let mut boundary = NON_JSON_RESPONSE_BODY_PREVIEW_BYTES;
        while !body_preview.is_char_boundary(boundary) {
            boundary = boundary.saturating_sub(1);
        }
        body_preview.truncate(boundary);
        body_preview.push_str(&format!(
            "... (truncated {} bytes)",
            body_len.saturating_sub(boundary)
        ));
    }
    body_preview
}

fn client_jsonrpc_message_fields(
    message: &ClientJsonRpcMessage,
) -> (Option<String>, Option<String>) {
    match message {
        JsonRpcMessage::Request(request) => (
            Some(request.request.method().to_string()),
            Some(request.id.to_string()),
        ),
        JsonRpcMessage::Response(response) => (None, Some(response.id.to_string())),
        JsonRpcMessage::Notification(notification) => {
            let method = match &notification.notification {
                ClientNotification::CancelledNotification(notification) => {
                    notification.method.as_str()
                }
                ClientNotification::ProgressNotification(notification) => {
                    notification.method.as_str()
                }
                ClientNotification::InitializedNotification(notification) => {
                    notification.method.as_str()
                }
                ClientNotification::RootsListChangedNotification(notification) => {
                    notification.method.as_str()
                }
                ClientNotification::CustomNotification(notification) => {
                    notification.method.as_str()
                }
                _ => return (None, None),
            };
            (Some(method.to_string()), None)
        }
        JsonRpcMessage::Error(error) => (None, error.id.as_ref().map(ToString::to_string)),
    }
}

fn log_post_message_http_error(
    uri: &str,
    mcp_method: Option<&str>,
    mcp_request_id: Option<&str>,
    has_session_id: bool,
    has_authorization_header: bool,
) {
    let parsed_url = url::Url::parse(uri).ok();
    tracing::warn!(
        endpoint_scheme = parsed_url
            .as_ref()
            .map(url::Url::scheme)
            .unwrap_or("<invalid>"),
        endpoint_host = parsed_url
            .as_ref()
            .and_then(url::Url::host_str)
            .unwrap_or("<invalid>"),
        endpoint_path = parsed_url
            .as_ref()
            .map(url::Url::path)
            .unwrap_or("<invalid>"),
        endpoint_has_query = parsed_url.as_ref().is_some_and(|url| url.query().is_some()),
        mcp_method = mcp_method.unwrap_or("<none>"),
        mcp_request_id = mcp_request_id.unwrap_or("<none>"),
        has_session_id = has_session_id,
        has_authorization_header = has_authorization_header,
        "streamable HTTP post_message failed"
    );
}

fn insert_header<Error>(
    headers: &mut HeaderMap,
    name: HeaderName,
    value: String,
    map_error: impl FnOnce(String) -> Error,
) -> std::result::Result<(), StreamableHttpError<Error>>
where
    Error: std::error::Error + Send + Sync + 'static,
{
    let value = HeaderValue::from_str(&value)
        .map_err(|error| StreamableHttpError::Client(map_error(error.to_string())))?;
    headers.insert(name, value);
    Ok(())
}

fn is_streamable_http_content_type(content_type: &str) -> bool {
    content_type
        .as_bytes()
        .starts_with(EVENT_STREAM_MIME_TYPE.as_bytes())
        || content_type
            .as_bytes()
            .starts_with(JSON_MIME_TYPE.as_bytes())
}

fn protocol_headers(headers: &HeaderMap) -> Vec<HttpHeader> {
    headers
        .iter()
        .filter_map(|(name, value)| {
            Some(HttpHeader {
                name: name.as_str().to_string(),
                value: std::str::from_utf8(value.as_bytes()).ok()?.to_string(),
                value_env_var: None,
            })
        })
        .collect()
}

fn response_header(headers: &[HttpHeader], name: impl AsRef<str>) -> Option<String> {
    let name = name.as_ref();
    headers
        .iter()
        .find(|header| header.name.eq_ignore_ascii_case(name))
        .map(|header| header.value.clone())
}

fn status_is_success(status: u16) -> bool {
    StatusCode::from_u16(status).is_ok_and(|status| status.is_success())
}

enum HttpRejection {
    RpcError(JsonRpcError),
    UnexpectedRpc,
    Http,
}

// A result, request, notification, or malformed RPC cannot authorize fallback.
// Ordinary gateway JSON (e.g. {"detail": ...}) is still an HTTP rejection.
fn classify_http_rejection(status: u16, body: &[u8]) -> HttpRejection {
    match serde_json::from_slice::<ServerJsonRpcMessage>(body) {
        Ok(JsonRpcMessage::Error(error)) => return HttpRejection::RpcError(error),
        Ok(_) => return HttpRejection::UnexpectedRpc,
        Err(_) => {}
    }
    let looks_like_rpc = |value: &serde_json::Value| {
        value.get("jsonrpc").is_some()
            || value.get("result").is_some()
            || value.get("method").is_some()
            // Gateways can repeat the HTTP status in error.code without an RPC envelope.
            || value.pointer("/error/code").is_some_and(|code| {
                code.is_number()
                    && (value.get("id").is_some() || code.as_u64() != Some(u64::from(status)))
            })
    };
    match serde_json::from_slice::<serde_json::Value>(body) {
        Ok(value)
            if looks_like_rpc(&value)
                || value
                    .as_array()
                    .is_some_and(|batch| batch.iter().any(looks_like_rpc)) =>
        {
            HttpRejection::UnexpectedRpc
        }
        Err(error) => {
            let body = body.trim_ascii_start();
            // Keep truncated batches and batches containing RPC objects distinct from
            // bracketed plain text such as "[ERROR] Expected initialize".
            if body.starts_with(b"{")
                || (body.starts_with(b"[") && (error.is_eof() || body.contains(&b'{')))
            {
                HttpRejection::UnexpectedRpc
            } else {
                HttpRejection::Http
            }
        }
        _ => HttpRejection::Http,
    }
}

fn is_modern_discovery_error(code: ErrorCode) -> bool {
    matches!(
        code,
        ErrorCode::HEADER_MISMATCH
            | ErrorCode::MISSING_REQUIRED_CLIENT_CAPABILITY
            | ErrorCode::UNSUPPORTED_PROTOCOL_VERSION
    )
}

fn mcp_redirect_policy(
    mode: StreamableHttpRedirectMode,
    headers: &HeaderMap,
    has_configured_headers: bool,
) -> HttpRedirectPolicy {
    if mode == StreamableHttpRedirectMode::Disabled
        || headers.contains_key("x-openai-agent-assertion")
        || headers
            .get(AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with("AgentAssertion "))
        || headers
            .get(HEADER_MCP_PROTOCOL_VERSION)
            .and_then(|value| value.to_str().ok())
            == Some(ProtocolVersion::V_2026_07_28.as_str())
        || (mode == StreamableHttpRedirectMode::AgentPluginV1
            && (has_configured_headers || headers.contains_key(AUTHORIZATION)))
    {
        HttpRedirectPolicy::Stop
    } else {
        HttpRedirectPolicy::Follow
    }
}

// Translate explicit legacy version offers and pre-dispatch rejections for rmcp.
// Leave ordinary correlated errors intact so Auto can decide whether to initialize.
pub(super) fn legacy_discovery_fallback_response(
    request: &ClientJsonRpcMessage,
    response: ServerJsonRpcMessage,
    allow_uncorrelated_http_rejection: bool,
) -> std::result::Result<ServerJsonRpcMessage, StreamableHttpError<StreamableHttpClientAdapterError>>
{
    let JsonRpcMessage::Request(request) = request else {
        return Ok(response);
    };
    if request.request.method() != DiscoverRequestMethod::VALUE {
        return Ok(response);
    }

    let requires_legacy_initialization = match &response {
        JsonRpcMessage::Response(response) if matches_response_id(&request.id, &response.id) => {
            match &response.result {
                ServerResult::DiscoverResult(result) => {
                    only_known_legacy_protocol_versions(&result.supported_versions)
                }
                _ => false,
            }
        }
        JsonRpcMessage::Error(error)
            if error
                .id
                .as_ref()
                .is_some_and(|id| matches_response_id(&request.id, id))
                && error.error.code == ErrorCode::UNSUPPORTED_PROTOCOL_VERSION
                && let Some(supported) = error
                    .error
                    .data
                    .as_ref()
                    .and_then(|data| data.get("supported")) =>
        {
            // A structured version offer takes precedence over the human-readable message.
            serde_json::from_value::<Vec<ProtocolVersion>>(supported.clone())
                .is_ok_and(|versions| only_known_legacy_protocol_versions(&versions))
        }
        JsonRpcMessage::Error(error)
            if error
                .id
                .as_ref()
                .is_some_and(|id| matches_response_id(&request.id, id)) =>
        {
            matches!(
                error.error.code,
                ErrorCode::UNSUPPORTED_PROTOCOL_VERSION
                    | ErrorCode::INVALID_REQUEST
                    | ErrorCode::INVALID_PARAMS
            ) && explicitly_rejects_modern_protocol_version(&error.error.message)
        }
        JsonRpcMessage::Error(error)
            if allow_uncorrelated_http_rejection
                && error.id.is_none()
                && error.error.code == LEGACY_HTTP_PREVALIDATION_ERROR_CODE =>
        {
            has_legacy_fallback_evidence(&error.error.message)
        }
        _ => false,
    };

    if requires_legacy_initialization {
        return Ok(ServerJsonRpcMessage::error(
            ErrorData::new(
                ErrorCode::METHOD_NOT_FOUND,
                "MCP discovery requires legacy initialization",
                None,
            ),
            Some(request.id.clone()),
        ));
    }
    if let JsonRpcMessage::Error(error) = &response
        && !error
            .id
            .as_ref()
            .is_some_and(|id| matches_response_id(&request.id, id))
    {
        return Err(StreamableHttpError::UnexpectedServerResponse(
            "server/discover error response did not match its request ID".into(),
        ));
    }
    Ok(response)
}

fn only_known_legacy_protocol_versions(versions: &[ProtocolVersion]) -> bool {
    !versions.is_empty() && versions.iter().all(is_known_legacy_protocol_version)
}

pub(super) fn is_known_legacy_protocol_version(version: &ProtocolVersion) -> bool {
    ProtocolVersion::KNOWN_VERSIONS.contains(version) && version < &ProtocolVersion::V_2026_07_28
}

fn explicitly_rejects_modern_protocol_version(message: &str) -> bool {
    message
        .trim()
        .eq_ignore_ascii_case("unsupported protocol version: 2026-07-28")
}

// Some legacy servers reject `server/discover` before assigning a JSON-RPC ID.
// A null-ID HTTP 400/-32000 does not, by itself, justify a downgrade.
// Retry `initialize` only for the exact missing-session error or a list of
// exclusively legacy versions that includes a version rmcp supports.
// These are compatibility hints, not proof of server identity; `initialize`
// negotiates the actual version, and 2025-06-18 is only our initial proposal.
fn has_legacy_fallback_evidence(message: &str) -> bool {
    if message == "Bad Request: No valid session ID provided" {
        return true;
    }

    let Some(supported) = message
        .strip_prefix("Bad Request: Unsupported protocol version: 2026-07-28 (supported versions: ")
        .or_else(|| {
            message.strip_prefix("Bad Request: Unsupported protocol version (supported versions: ")
        })
        .and_then(|supported| supported.strip_suffix(')'))
    else {
        return false;
    };

    let versions = supported.split(',').map(str::trim).collect::<Vec<_>>();
    !versions.is_empty()
        && ProtocolVersion::KNOWN_VERSIONS
            .iter()
            .any(|known| versions.contains(&known.as_str()))
        && versions.iter().all(|version| {
            let bytes = version.as_bytes();
            bytes.len() == 10
                && bytes[4] == b'-'
                && bytes[7] == b'-'
                && bytes
                    .iter()
                    .enumerate()
                    .all(|(index, byte)| matches!(index, 4 | 7) || byte.is_ascii_digit())
                && *version < "2026-07-28"
        })
}

async fn collect_body(
    body_stream: &mut HttpResponseBodyStream,
    maximum_bytes: Option<usize>,
) -> std::result::Result<Vec<u8>, StreamableHttpError<StreamableHttpClientAdapterError>> {
    let mut body = Vec::new();
    while let Some(chunk) = body_stream
        .recv()
        .await
        .map_err(StreamableHttpClientAdapterError::from)
        .map_err(StreamableHttpError::Client)?
    {
        if let Some(maximum_bytes) = maximum_bytes
            && chunk.len() > maximum_bytes.saturating_sub(body.len())
        {
            return Err(StreamableHttpError::Client(
                StreamableHttpClientAdapterError::ResponseTooLarge { maximum_bytes },
            ));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn sse_stream_from_body(
    body_stream: HttpResponseBodyStream,
    maximum_event_bytes: Option<usize>,
) -> BoxStream<'static, std::result::Result<Sse, sse_stream::Error>> {
    SseStream::from_bytes_stream(stream::unfold(
        (body_stream, SseEventSizeLimit::new(maximum_event_bytes)),
        |(mut body_stream, mut size_limit)| async move {
            match body_stream.recv().await {
                Ok(Some(bytes)) => {
                    if let Err(error) = size_limit.observe(&bytes) {
                        Some((Err(error), (body_stream, size_limit)))
                    } else {
                        Some((Ok(Bytes::from(bytes)), (body_stream, size_limit)))
                    }
                }
                Ok(None) => None,
                Err(error) => Some((Err(io::Error::other(error)), (body_stream, size_limit))),
            }
        },
    ))
    .boxed()
}

struct SseEventSizeLimit {
    maximum_bytes: Option<usize>,
    retained_bytes: usize,
    line_bytes: usize,
    line_is_comment: bool,
    previous_was_carriage_return: bool,
    failed: bool,
}

impl SseEventSizeLimit {
    fn new(maximum_bytes: Option<usize>) -> Self {
        Self {
            maximum_bytes,
            retained_bytes: 0,
            line_bytes: 0,
            line_is_comment: false,
            previous_was_carriage_return: false,
            failed: false,
        }
    }

    fn observe(&mut self, bytes: &[u8]) -> io::Result<()> {
        if self.failed {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "oversized MCP SSE event was already rejected",
            ));
        }
        let Some(maximum_bytes) = self.maximum_bytes else {
            return Ok(());
        };

        for &byte in bytes {
            if self.previous_was_carriage_return {
                self.previous_was_carriage_return = false;
                if byte == b'\n' {
                    continue;
                }
            }

            match byte {
                b'\r' => {
                    self.finish_line(maximum_bytes)?;
                    self.previous_was_carriage_return = true;
                }
                b'\n' => self.finish_line(maximum_bytes)?,
                _ => {
                    if self.line_bytes == 0 {
                        self.line_is_comment = byte == b':';
                    }
                    self.line_bytes = self.line_bytes.saturating_add(1);
                    self.check_limit(maximum_bytes)?;
                }
            }
        }
        Ok(())
    }

    fn finish_line(&mut self, maximum_bytes: usize) -> io::Result<()> {
        if self.line_bytes == 0 {
            self.retained_bytes = 0;
        } else if !self.line_is_comment {
            // The SSE parser inserts a newline when joining multiple data fields.
            self.retained_bytes = self
                .retained_bytes
                .saturating_add(self.line_bytes)
                .saturating_add(1);
        }

        self.line_bytes = 0;
        self.line_is_comment = false;
        self.check_limit(maximum_bytes)
    }

    fn check_limit(&mut self, maximum_bytes: usize) -> io::Result<()> {
        if self.retained_bytes.saturating_add(self.line_bytes) > maximum_bytes {
            self.failed = true;
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("MCP response body exceeds {maximum_bytes} bytes"),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "http_client_adapter_tests.rs"]
mod tests;
