use crate::auth::SharedAuthProvider;
use crate::endpoint::realtime_websocket::RealtimeEventParser;
use crate::endpoint::realtime_websocket::RealtimeSessionConfig;
use crate::endpoint::realtime_websocket::session_update_session_json;
use crate::endpoint::session::EndpointSession;
use crate::error::ApiError;
use crate::provider::Provider;
use bytes::Bytes;
use codex_client::EncodedJsonBody;
use codex_client::HttpTransport;
use codex_client::Request;
use codex_client::RequestBody;
use codex_client::RequestTelemetry;
use http::HeaderMap;
use http::HeaderValue;
use http::Method;
use http::header::CONTENT_TYPE;
use http::header::LOCATION;
use serde::Serialize;
use serde_json::Value;
use serde_json::to_string;
use serde_json::to_value;
use std::sync::Arc;
use tracing::instrument;

const MULTIPART_BOUNDARY: &str = "codex-realtime-call-boundary";
const MULTIPART_CONTENT_TYPE: &str = "multipart/form-data; boundary=codex-realtime-call-boundary";
const LOCAL_VOICE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(/*secs*/ 20);

pub struct RealtimeCallClient<T: HttpTransport> {
    session: EndpointSession<T>,
}

/// Answer from creating a WebRTC Realtime call.
///
/// `sdp` configures the peer connection. `call_id` is parsed from the response `Location` header
/// and is later used by the server-side sideband WebSocket to join this exact call.
#[derive(Clone, PartialEq, Eq)]
pub struct RealtimeCallResponse {
    pub sdp: String,
    pub call_id: String,
}

impl std::fmt::Debug for RealtimeCallResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RealtimeCallResponse")
            .finish_non_exhaustive()
    }
}

#[derive(Serialize)]
struct BackendRealtimeCallRequest<'a> {
    sdp: &'a str,
    session: &'a Value,
}

impl<T: HttpTransport> RealtimeCallClient<T> {
    pub fn new(transport: T, provider: Provider, auth: SharedAuthProvider) -> Self {
        Self {
            // Both the SDP offer and the response Location contain private call data.
            session: EndpointSession::new(transport.without_request_logging(), provider, auth),
        }
    }

    pub fn with_telemetry(self, request: Option<Arc<dyn RequestTelemetry>>) -> Self {
        Self {
            session: self.session.with_request_telemetry(request),
        }
    }

    fn path() -> &'static str {
        "realtime/calls"
    }

    fn path_for_session(&self, event_parser: RealtimeEventParser) -> &'static str {
        if self.uses_backend_request_shape() {
            return Self::path();
        }

        match event_parser {
            RealtimeEventParser::FramelessBidi => "live",
            RealtimeEventParser::V1 | RealtimeEventParser::RealtimeV2 => Self::path(),
        }
    }

    fn uses_backend_request_shape(&self) -> bool {
        self.session.provider().base_url.contains("/backend-api")
    }

    #[instrument(
        name = "realtime_call.create",
        level = "info",
        skip_all,
        fields(
            http.method = "POST",
            api.path = "realtime/calls"
        )
    )]
    pub async fn create(&self, sdp: String) -> Result<RealtimeCallResponse, ApiError> {
        self.create_with_headers(sdp, HeaderMap::new()).await
    }

    pub async fn create_with_session(
        &self,
        sdp: String,
        session_config: RealtimeSessionConfig,
    ) -> Result<RealtimeCallResponse, ApiError> {
        self.create_with_session_and_headers(sdp, session_config, HeaderMap::new())
            .await
    }

    pub async fn create_with_headers(
        &self,
        sdp: String,
        extra_headers: HeaderMap,
    ) -> Result<RealtimeCallResponse, ApiError> {
        let resp = self
            .session
            .execute_with(
                Method::POST,
                Self::path(),
                extra_headers,
                /*body*/ None,
                |req| {
                    req.headers
                        .insert(CONTENT_TYPE, HeaderValue::from_static("application/sdp"));
                    req.body = Some(RequestBody::Raw(Bytes::from(sdp.clone())));
                },
            )
            .await?;

        let sdp = decode_sdp_response(resp.body.as_ref())?;
        let call_id = decode_call_id_from_location(&resp.headers)?;

        Ok(RealtimeCallResponse { sdp, call_id })
    }

    /// Create one fresh WebRTC connection. Core attaches only after we have a valid Live ID.
    pub async fn create_local_voice(
        &self,
        sdp: String,
        thread_id: &str,
        model: &str,
        headers: HeaderMap,
    ) -> Result<RealtimeCallResponse, ApiError> {
        let mut body = EncodedJsonBody::encode(&serde_json::json!({
            "app": {"product":"codex", "execution_variant":"local", "thread_id":thread_id, "model":model},
            "transport": {"type":"webrtc", "sdp":sdp},
        }))
        .map_err(|_| ApiError::Stream("Voice call activation failed".into()))?;
        // Keep ICE credentials out of Debug output even when HTTP tracing is disabled.
        body.omit_from_logs();
        let response = self
            .session
            .execute_with(
                Method::POST,
                "voice/connections",
                headers,
                /*body*/ None,
                |request| {
                    request.body = Some(RequestBody::EncodedJson(body.clone()));
                    request.timeout = Some(LOCAL_VOICE_TIMEOUT);
                },
            )
            .await
            .map_err(|err| match err {
                ApiError::Transport(codex_client::TransportError::Timeout) => {
                    ApiError::Stream("Voice call activation timed out".into())
                }
                _ => ApiError::Stream("Voice call activation failed".into()),
            })?;
        decode_local_voice_answer(&response.body)
    }

    pub async fn create_with_session_and_headers(
        &self,
        sdp: String,
        session_config: RealtimeSessionConfig,
        extra_headers: HeaderMap,
    ) -> Result<RealtimeCallResponse, ApiError> {
        // WebRTC can begin inference as soon as the peer connection comes up, so the initial
        // session payload is sent with call creation. Legacy sidebands still send session.update
        // after joining; Frameless sidebands attach to the session that is already running.
        validate_avas_session_config(&session_config)?;
        let event_parser = session_config.event_parser;
        let path = self.path_for_session(event_parser);
        let mut session = realtime_session_json(session_config)?;
        if let Some(session) = session.as_object_mut() {
            session.remove("id");
        }
        // TODO(aibrahim): Align the SIWC route with the API multipart shape and remove this branch.
        if self.uses_backend_request_shape() {
            let body = to_value(BackendRealtimeCallRequest {
                sdp: &sdp,
                session: &session,
            })
            .map_err(|err| ApiError::Stream(format!("failed to encode realtime call: {err}")))?;
            let resp = self
                .session
                .execute_with(Method::POST, path, extra_headers, Some(body), |request| {
                    configure_realtime_call_request(
                        request,
                        event_parser,
                        /*uses_backend_request_shape*/ true,
                    )
                })
                .await?;
            let sdp = decode_sdp_response(resp.body.as_ref())?;
            let call_id = decode_call_id_from_location(&resp.headers)?;
            return Ok(RealtimeCallResponse { sdp, call_id });
        }

        let session = to_string(&session).map_err(|err| ApiError::InvalidRequest {
            message: err.to_string(),
        })?;
        let mut body = Vec::new();
        body.extend_from_slice(format!("--{MULTIPART_BOUNDARY}\r\n").as_bytes());
        body.extend_from_slice(b"Content-Disposition: form-data; name=\"sdp\"\r\n");
        body.extend_from_slice(b"Content-Type: application/sdp\r\n\r\n");
        body.extend_from_slice(sdp.as_bytes());
        body.extend_from_slice(b"\r\n");
        body.extend_from_slice(format!("--{MULTIPART_BOUNDARY}\r\n").as_bytes());
        body.extend_from_slice(b"Content-Disposition: form-data; name=\"session\"\r\n");
        body.extend_from_slice(b"Content-Type: application/json\r\n\r\n");
        body.extend_from_slice(session.as_bytes());
        body.extend_from_slice(b"\r\n");
        body.extend_from_slice(format!("--{MULTIPART_BOUNDARY}--\r\n").as_bytes());

        let resp = self
            .session
            .execute_with(
                Method::POST,
                path,
                extra_headers,
                /*body*/ None,
                |req| {
                    configure_realtime_call_request(
                        req,
                        event_parser,
                        /*uses_backend_request_shape*/ false,
                    );
                    req.headers.insert(
                        CONTENT_TYPE,
                        HeaderValue::from_static(MULTIPART_CONTENT_TYPE),
                    );
                    req.body = Some(RequestBody::Raw(Bytes::from(body.clone())));
                },
            )
            .await?;

        let sdp = decode_sdp_response(resp.body.as_ref())?;
        let call_id = decode_call_id_from_location(&resp.headers)?;

        Ok(RealtimeCallResponse { sdp, call_id })
    }
}

fn configure_realtime_call_request(
    request: &mut Request,
    event_parser: RealtimeEventParser,
    uses_backend_request_shape: bool,
) {
    if event_parser == RealtimeEventParser::V1
        || (uses_backend_request_shape && event_parser == RealtimeEventParser::FramelessBidi)
    {
        append_query_pair(&mut request.url, "intent", "quicksilver");
        append_query_pair(&mut request.url, "architecture", "avas");
    }
}

fn validate_avas_session_config(session_config: &RealtimeSessionConfig) -> Result<(), ApiError> {
    if session_config.event_parser == RealtimeEventParser::RealtimeV2 {
        return Err(ApiError::InvalidRequest {
            message: "AVAS realtime calls require realtime v1 or v3".to_string(),
        });
    }
    Ok(())
}

fn append_query_pair(url: &mut String, key: &str, value: &str) {
    if url.contains('?') {
        url.push('&');
    } else {
        url.push('?');
    }
    url.push_str(key);
    url.push('=');
    url.push_str(value);
}

fn realtime_session_json(session_config: RealtimeSessionConfig) -> Result<Value, ApiError> {
    session_update_session_json(session_config)
        .map_err(|err| ApiError::Stream(format!("failed to encode realtime call session: {err}")))
}

fn decode_local_voice_answer(body: &[u8]) -> Result<RealtimeCallResponse, ApiError> {
    let invalid = || ApiError::Stream("Invalid voice call answer".into());
    let answer: Value = serde_json::from_slice(body).map_err(|_| invalid())?;
    if answer["transport"]["type"] != "webrtc" {
        return Err(invalid());
    }
    let call_id = answer["call_id"]
        .as_str()
        .filter(|id| {
            id.strip_prefix("live_")
                .is_some_and(|suffix| !suffix.is_empty())
                && id.len() <= 256
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        })
        .ok_or_else(invalid)?;
    let sdp = answer["transport"]["sdp"]
        .as_str()
        .filter(|sdp| !sdp.trim().is_empty() && sdp.len() <= 64 * 1024)
        .ok_or_else(invalid)?;
    Ok(RealtimeCallResponse {
        call_id: call_id.into(),
        sdp: sdp.into(),
    })
}

fn decode_sdp_response(body: &[u8]) -> Result<String, ApiError> {
    String::from_utf8(body.to_vec()).map_err(|err| {
        ApiError::Stream(format!(
            "failed to decode realtime call SDP response: {err}"
        ))
    })
}

fn decode_call_id_from_location(headers: &HeaderMap) -> Result<String, ApiError> {
    let location = headers
        .get(LOCATION)
        .ok_or_else(|| ApiError::Stream("realtime call response missing Location".to_string()))?
        .to_str()
        .map_err(|err| ApiError::Stream(format!("invalid realtime call Location: {err}")))?;

    location
        .split('?')
        .next()
        .unwrap_or(location)
        .rsplit('/')
        .find(|segment| is_realtime_call_id_segment(segment))
        .map(str::to_string)
        .ok_or_else(|| {
            ApiError::Stream("realtime call Location does not contain a call id".to_string())
        })
}

fn is_realtime_call_id_segment(segment: &str) -> bool {
    if segment.starts_with("rtc_") && segment.len() > "rtc_".len() {
        return true;
    }

    if segment.len() != 36 {
        return false;
    }

    segment.char_indices().all(|(index, ch)| match index {
        8 | 13 | 18 | 23 => ch == '-',
        _ => ch.is_ascii_hexdigit(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::AuthProvider;
    use crate::endpoint::realtime_websocket::RealtimeEventParser;
    use crate::endpoint::realtime_websocket::RealtimeOutputModality;
    use crate::endpoint::realtime_websocket::RealtimeSessionMode;
    use crate::provider::RetryConfig;
    use codex_client::Request;
    use codex_client::Response;
    use codex_client::StreamResponse;
    use codex_client::TransportError;
    use codex_protocol::protocol::ConversationTextParams;
    use codex_protocol::protocol::ConversationTextRole;
    use http::StatusCode;
    use pretty_assertions::assert_eq;
    use std::sync::Mutex;
    use std::time::Duration;

    #[tokio::test]
    async fn local_voice_redacts_the_offer_without_changing_the_wire_request() {
        let transport = CapturingTransport::new();
        let client = RealtimeCallClient::new(
            transport.clone(),
            provider("https://example.com"),
            Arc::new(DummyAuth),
        );
        let offer = "v=0\r\na=ice-pwd:synthetic-password\r\n";
        client
            .create_local_voice(offer.into(), "thread", "model", HeaderMap::new())
            .await
            .expect_err("the capturing transport returns raw SDP instead of a Live answer");

        let request = transport.last_request.lock().unwrap().take().unwrap();
        let mut expected = request.clone();
        expected.body = Some(RequestBody::Json(serde_json::json!({
            "app": {"product": "codex", "execution_variant": "local", "thread_id": "thread", "model": "model"},
            "transport": {"type": "webrtc", "sdp": offer},
        })));
        let wire = expected.prepare_body_for_send().unwrap();
        let prepared = request.clone().into_prepared().unwrap();
        for req in [request, prepared] {
            assert!(!format!("{req:?}").contains("synthetic-password"));
            assert_eq!(req.prepare_body_for_send().unwrap(), wire);
        }
    }

    #[tokio::test]
    async fn local_voice_times_out_after_one_post_when_the_answer_stalls() {
        use codex_http_client::ClientRouteClass;
        use codex_http_client::HttpClientFactory;
        use codex_http_client::OutboundProxyPolicy;
        use codex_http_client::ReqwestTransport;
        use tokio::io::AsyncBufReadExt;
        use tokio::io::AsyncWriteExt;
        use tokio::io::BufReader;
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let factory = HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault);
        let transport = ReqwestTransport::from_http_client(
            factory.build_client(&url, ClientRouteClass::Api).unwrap(),
        );
        // Match the CLI's no-retry policy for non-idempotent offers.
        let mut provider = provider(&url);
        provider.retry.max_attempts = 0;
        let client = RealtimeCallClient::new(transport, provider, Arc::new(DummyAuth));
        let call = client.create_local_voice("offer".into(), "thread", "model", HeaderMap::new());
        tokio::pin!(call);
        let start_answer = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut line = String::new();
            BufReader::new(&mut stream)
                .read_line(&mut line)
                .await
                .unwrap();
            assert_eq!(line, "POST /voice/connections HTTP/1.1\r\n");
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n{")
                .await
                .unwrap();
            stream
        };
        let _open_stream = tokio::select! {
            stream = start_answer => stream,
            _ = &mut call => panic!("call ended before the gateway started its answer"),
        };
        // Keep the partially written body open while the request deadline expires.
        tokio::time::pause();
        tokio::select! {
            _ = listener.accept() => panic!("a stalled answer must not replay the offer"),
            _ = tokio::time::sleep(LOCAL_VOICE_TIMEOUT + Duration::from_secs(/*secs*/ 1)) => {
                panic!("the POST must have a deadline");
            }
            result = call => {
                assert_eq!(result.unwrap_err().to_string(), "stream error: Voice call activation timed out");
            }
        }
    }

    #[test]
    fn local_voice_requires_a_live_id_and_webrtc_answer() {
        let transport = serde_json::json!({"type": "webrtc", "sdp": "v=answer"});
        for answer in [
            serde_json::json!({"session": {"id": "live_nested"}, "transport": transport}),
            serde_json::json!({"call_id": "rtc_old", "transport": transport}),
            serde_json::json!({"call_id": "live_", "transport": transport}),
            serde_json::json!({"call_id": "live_a/b", "transport": transport}),
            serde_json::json!({"call_id": "live_a", "transport": {"type": "ws", "sdp": "v=answer"}}),
            serde_json::json!({"call_id": "live_a", "transport": {"type": "webrtc", "sdp": " "}}),
        ] {
            assert!(decode_local_voice_answer(answer.to_string().as_bytes()).is_err());
        }
    }

    #[derive(Clone)]
    struct CapturingTransport {
        last_request: Arc<Mutex<Option<Request>>>,
        response_headers: HeaderMap,
    }

    impl CapturingTransport {
        fn new() -> Self {
            Self::with_location("/v1/realtime/calls/rtc_test")
        }

        fn with_location(location: &str) -> Self {
            let mut response_headers = HeaderMap::new();
            response_headers.insert(LOCATION, HeaderValue::from_str(location).unwrap());
            Self {
                last_request: Arc::new(Mutex::new(None)),
                response_headers,
            }
        }

        fn without_location() -> Self {
            Self {
                last_request: Arc::new(Mutex::new(None)),
                response_headers: HeaderMap::new(),
            }
        }
    }

    impl HttpTransport for CapturingTransport {
        async fn execute(&self, req: Request) -> Result<Response, TransportError> {
            *self.last_request.lock().unwrap() = Some(req);
            Ok(Response {
                status: StatusCode::OK,
                headers: self.response_headers.clone(),
                body: Bytes::from_static(b"v=0\r\n"),
            })
        }

        async fn stream(&self, _req: Request) -> Result<StreamResponse, TransportError> {
            Err(TransportError::Build("stream should not run".to_string()))
        }
    }

    #[derive(Clone, Default)]
    struct DummyAuth;

    impl AuthProvider for DummyAuth {
        fn add_auth_headers(&self, headers: &mut HeaderMap) -> Result<(), crate::AuthError> {
            headers.insert(
                http::header::AUTHORIZATION,
                HeaderValue::from_static("Bearer test-token"),
            );
            Ok(())
        }
    }

    fn provider(base_url: &str) -> Provider {
        Provider {
            name: "test".to_string(),
            base_url: base_url.to_string(),
            query_params: None,
            headers: HeaderMap::new(),
            retry: RetryConfig {
                max_attempts: 1,
                base_delay: Duration::from_millis(1),
                retry_429: false,
                retry_5xx: true,
                retry_transport: true,
            },
            stream_idle_timeout: Duration::from_secs(1),
        }
    }

    fn realtime_session_config(session_id: &str) -> RealtimeSessionConfig {
        RealtimeSessionConfig {
            instructions: "hi".to_string(),
            initial_items: Vec::new(),
            delegation_ack_filler: None,
            model: Some("gpt-realtime".to_string()),
            session_id: Some(session_id.to_string()),
            event_parser: RealtimeEventParser::V1,
            session_mode: RealtimeSessionMode::Conversational,
            output_modality: RealtimeOutputModality::Audio,
        }
    }

    fn realtime_v2_session_config(session_id: &str) -> RealtimeSessionConfig {
        RealtimeSessionConfig {
            event_parser: RealtimeEventParser::RealtimeV2,
            ..realtime_session_config(session_id)
        }
    }

    fn frameless_bidi_session_config(session_id: &str) -> RealtimeSessionConfig {
        RealtimeSessionConfig {
            event_parser: RealtimeEventParser::FramelessBidi,
            ..realtime_session_config(session_id)
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn call_creation_keeps_offer_and_location_out_of_http_logs() {
        use codex_http_client::ClientRouteClass;
        use codex_http_client::HttpClientFactory;
        use codex_http_client::OutboundProxyPolicy;
        use codex_http_client::ReqwestTransport;
        use codex_http_client::RouteAwareClientPool;
        use tracing_subscriber::util::SubscriberInitExt;

        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(
                wiremock::ResponseTemplate::new(201)
                    .insert_header("location", "/realtime/calls/rtc_private")
                    .set_body_string("v=answer"),
            )
            .mount(&server)
            .await;
        let url = format!("{}/backend-api", server.uri());
        let factory = HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault);
        // Keep parallel tests from caching these callsites as disabled.
        let _quiet = tracing::Dispatch::new(
            tracing_subscriber::fmt()
                .with_max_level(tracing::level_filters::LevelFilter::OFF)
                .finish(),
        );
        for transport in [
            ReqwestTransport::from_http_client(
                factory.build_client(&url, ClientRouteClass::Api).unwrap(),
            ),
            ReqwestTransport::from_route_aware_client_pool(RouteAwareClientPool::new(
                factory,
                ClientRouteClass::Api,
            )),
        ] {
            let log = tempfile::NamedTempFile::new().unwrap();
            let _guard = tracing_subscriber::fmt()
                .with_max_level(tracing::Level::TRACE)
                .with_writer(log.reopen().unwrap())
                .finish()
                .set_default();
            // Warm the shared connection cache and prove both diagnostics are enabled.
            let control = Request::new(Method::POST, url.clone()).with_json(&"control_body");
            transport.execute(control).await.unwrap();
            let before = std::fs::read_to_string(log.path()).unwrap();
            assert!(before.contains("control_body"));
            assert!(before.contains("rtc_private"));

            let client = RealtimeCallClient::new(transport, provider(&url), Arc::new(DummyAuth));
            let call = client
                .create_with_session("private_offer".into(), realtime_session_config("session"))
                .await
                .unwrap();
            assert_eq!(call.call_id, "rtc_private");
            let after = std::fs::read_to_string(log.path()).unwrap();
            let call_logs = &after[before.len()..];
            assert!(!call_logs.contains("private_offer"));
            assert!(!call_logs.contains("rtc_private"));
        }
    }

    #[tokio::test]
    async fn sends_sdp_offer_as_raw_body() {
        let transport = CapturingTransport::new();
        let client = RealtimeCallClient::new(
            transport.clone(),
            provider("https://api.openai.com/v1"),
            Arc::new(DummyAuth),
        );

        let response = client
            .create("v=offer\r\n".to_string())
            .await
            .expect("request should succeed");

        assert_eq!(
            response,
            RealtimeCallResponse {
                sdp: "v=0\r\n".to_string(),
                call_id: "rtc_test".to_string(),
            }
        );

        let request = transport.last_request.lock().unwrap().clone().unwrap();
        assert_eq!(request.method, Method::POST);
        assert_eq!(request.url, "https://api.openai.com/v1/realtime/calls");
        assert_eq!(
            request.headers.get(CONTENT_TYPE).unwrap(),
            HeaderValue::from_static("application/sdp")
        );
        assert_eq!(
            request
                .headers
                .get(http::header::AUTHORIZATION)
                .and_then(|value| value.to_str().ok()),
            Some("Bearer test-token")
        );
        assert_eq!(
            request.body,
            Some(RequestBody::Raw(Bytes::from_static(b"v=offer\r\n")))
        );
    }

    #[tokio::test]
    async fn extracts_call_id_from_forwarded_backend_location() {
        let transport =
            CapturingTransport::with_location("/v1/realtime/calls/calls/rtc_backend_test");
        let client = RealtimeCallClient::new(
            transport.clone(),
            provider("https://chatgpt.com/backend-api/codex"),
            Arc::new(DummyAuth),
        );

        let response = client
            .create("v=offer\r\n".to_string())
            .await
            .expect("request should succeed");

        assert_eq!(
            response,
            RealtimeCallResponse {
                sdp: "v=0\r\n".to_string(),
                call_id: "rtc_backend_test".to_string(),
            }
        );

        let request = transport.last_request.lock().unwrap().clone().unwrap();
        assert_eq!(request.method, Method::POST);
        assert_eq!(
            request.url,
            "https://chatgpt.com/backend-api/codex/realtime/calls"
        );
        assert_eq!(
            request.body,
            Some(RequestBody::Raw(Bytes::from_static(b"v=offer\r\n")))
        );
    }

    #[tokio::test]
    async fn sends_api_session_call_as_multipart_body() {
        let transport = CapturingTransport::new();
        let client = RealtimeCallClient::new(
            transport.clone(),
            provider("https://api.openai.com/v1"),
            Arc::new(DummyAuth),
        );

        let response = client
            .create_with_session(
                "v=offer\r\n".to_string(),
                realtime_session_config("sess-api"),
            )
            .await
            .expect("request should succeed");

        assert_eq!(
            response,
            RealtimeCallResponse {
                sdp: "v=0\r\n".to_string(),
                call_id: "rtc_test".to_string(),
            }
        );

        let request = transport.last_request.lock().unwrap().clone().unwrap();
        assert_eq!(request.method, Method::POST);
        assert_eq!(
            request.url,
            "https://api.openai.com/v1/realtime/calls?intent=quicksilver&architecture=avas"
        );
        assert_eq!(
            request.headers.get(CONTENT_TYPE).unwrap(),
            HeaderValue::from_static(MULTIPART_CONTENT_TYPE)
        );
        let Some(RequestBody::Raw(body)) = request.body else {
            panic!("multipart body should be raw");
        };
        let body = std::str::from_utf8(&body).expect("multipart body should be utf-8");
        let mut session = realtime_session_json(realtime_session_config("sess-api"))
            .expect("session should encode");
        session
            .as_object_mut()
            .expect("session should be an object")
            .remove("id");
        let session = to_string(&session).expect("session should serialize");
        assert_eq!(
            body,
            format!(
                "--codex-realtime-call-boundary\r\n\
                 Content-Disposition: form-data; name=\"sdp\"\r\n\
                 Content-Type: application/sdp\r\n\
                 \r\n\
                 v=offer\r\n\
                 \r\n\
                 --codex-realtime-call-boundary\r\n\
                 Content-Disposition: form-data; name=\"session\"\r\n\
                 Content-Type: application/json\r\n\
                 \r\n\
                 {session}\r\n\
                 --codex-realtime-call-boundary--\r\n"
            )
        );
    }

    #[tokio::test]
    async fn sends_frameless_session_call_to_live_without_legacy_query_params() {
        let transport = CapturingTransport::with_location("/v1/live/rtc_frameless");
        let client = RealtimeCallClient::new(
            transport.clone(),
            provider("https://api.openai.com/v1"),
            Arc::new(DummyAuth),
        );

        let session_config = frameless_bidi_session_config("sess-api");
        let response = client
            .create_with_session("v=offer\r\n".to_string(), session_config)
            .await
            .expect("request should succeed");

        assert_eq!(response.call_id, "rtc_frameless");
        let request = transport.last_request.lock().unwrap().clone().unwrap();
        assert_eq!(request.method, Method::POST);
        assert_eq!(request.url, "https://api.openai.com/v1/live");
        let Some(RequestBody::Raw(body)) = request.body else {
            panic!("multipart body should be raw");
        };
        let body = std::str::from_utf8(&body).expect("multipart body should be utf-8");
        assert!(body.contains("\"model\":\"gpt-realtime\""));
        assert!(body.contains("\"delegation\":{\"type\":\"client\"}"));
        assert!(!body.contains("\"id\":\"sess-api\""));
        let session: Value = serde_json::from_str(
            body.lines()
                .find(|line| line.starts_with('{'))
                .expect("multipart body should contain session JSON"),
        )
        .expect("session should be JSON");
        assert!(session.pointer("/audio/output/voice").is_none());
    }

    #[tokio::test]
    async fn sends_session_call_with_avas_query_params() {
        let transport = CapturingTransport::new();
        let client = RealtimeCallClient::new(
            transport.clone(),
            provider("https://api.openai.com/v1"),
            Arc::new(DummyAuth),
        );

        let response = client
            .create_with_session_and_headers(
                "v=offer\r\n".to_string(),
                realtime_session_config("sess-api"),
                HeaderMap::new(),
            )
            .await
            .expect("request should succeed");

        assert_eq!(
            response,
            RealtimeCallResponse {
                sdp: "v=0\r\n".to_string(),
                call_id: "rtc_test".to_string(),
            }
        );

        let request = transport.last_request.lock().unwrap().clone().unwrap();
        assert_eq!(request.method, Method::POST);
        assert_eq!(
            request.url,
            "https://api.openai.com/v1/realtime/calls?intent=quicksilver&architecture=avas"
        );
    }

    #[tokio::test]
    async fn rejects_v2_session_call_before_sending_request() {
        let transport = CapturingTransport::new();
        let client = RealtimeCallClient::new(
            transport.clone(),
            provider("https://api.openai.com/v1"),
            Arc::new(DummyAuth),
        );

        let err = client
            .create_with_session(
                "v=offer\r\n".to_string(),
                realtime_v2_session_config("sess-api"),
            )
            .await
            .expect_err("v2 session config should be rejected");

        assert_eq!(
            err.to_string(),
            "invalid request: AVAS realtime calls require realtime v1 or v3"
        );
        assert!(transport.last_request.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn sends_backend_session_call_as_json_body() {
        let transport = CapturingTransport::new();
        let client = RealtimeCallClient::new(
            transport.clone(),
            provider("https://chatgpt.com/backend-api/codex"),
            Arc::new(DummyAuth),
        );

        let response = client
            .create_with_session(
                "v=offer\r\n".to_string(),
                realtime_session_config("sess-backend"),
            )
            .await
            .expect("request should succeed");

        assert_eq!(
            response,
            RealtimeCallResponse {
                sdp: "v=0\r\n".to_string(),
                call_id: "rtc_test".to_string(),
            }
        );

        let request = transport.last_request.lock().unwrap().clone().unwrap();
        assert_eq!(request.method, Method::POST);
        assert_eq!(
            request.url,
            "https://chatgpt.com/backend-api/codex/realtime/calls?intent=quicksilver&architecture=avas"
        );
        let mut expected_session = realtime_session_json(realtime_session_config("sess-backend"))
            .expect("session should encode");
        expected_session
            .as_object_mut()
            .expect("session should be an object")
            .remove("id");
        assert_eq!(
            request.body,
            Some(RequestBody::Json(
                to_value(BackendRealtimeCallRequest {
                    sdp: "v=offer\r\n",
                    session: &expected_session,
                })
                .expect("request should encode")
            ))
        );
    }

    #[tokio::test]
    async fn sends_backend_frameless_session_call_to_realtime_calls() {
        let transport = CapturingTransport::with_location("/v1/live/rtc_backend_frameless");
        let client = RealtimeCallClient::new(
            transport.clone(),
            provider("https://chatgpt.com/backend-api/codex"),
            Arc::new(DummyAuth),
        );
        let mut session_config = frameless_bidi_session_config("sess-backend");
        session_config.initial_items = vec![
            ConversationTextParams {
                text: "Remember this.".to_string(),
                role: ConversationTextRole::Developer,
            },
            ConversationTextParams {
                text: "Understood.".to_string(),
                role: ConversationTextRole::Assistant,
            },
        ];

        let response = client
            .create_with_session("v=offer\r\n".to_string(), session_config)
            .await
            .expect("request should succeed");

        assert_eq!(response.call_id, "rtc_backend_frameless");
        let request = transport.last_request.lock().unwrap().clone().unwrap();
        assert_eq!(request.method, Method::POST);
        assert_eq!(
            request.url,
            "https://chatgpt.com/backend-api/codex/realtime/calls?intent=quicksilver&architecture=avas"
        );
        let Some(RequestBody::Json(body)) = request.body else {
            panic!("backend request body should be JSON");
        };
        assert_eq!(body["session"]["delegation"]["type"], "client");
        assert!(body.pointer("/session/audio/output/voice").is_none());
        assert!(body["session"].get("id").is_none());
        assert_eq!(
            body["session"]["initial_items"],
            serde_json::json!([
                {
                    "type": "message",
                    "role": "developer",
                    "content": [{"type": "input_text", "text": "Remember this."}],
                },
                {
                    "type": "message",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": "Understood."}],
                },
            ])
        );
    }

    #[tokio::test]
    async fn errors_when_location_is_missing() {
        let transport = CapturingTransport::without_location();
        let client = RealtimeCallClient::new(
            transport,
            provider("https://api.openai.com/v1"),
            Arc::new(DummyAuth),
        );

        let err = client
            .create("v=offer\r\n".to_string())
            .await
            .expect_err("request should require Location");

        assert_eq!(
            err.to_string(),
            "stream error: realtime call response missing Location"
        );
    }

    #[test]
    fn rejects_location_without_call_id() {
        let mut headers = HeaderMap::new();
        headers.insert(LOCATION, HeaderValue::from_static("/v1/realtime/calls"));

        let err = decode_call_id_from_location(&headers)
            .expect_err("Location without rtc_ segment should fail");

        assert_eq!(
            err.to_string(),
            "stream error: realtime call Location does not contain a call id"
        );
    }

    #[test]
    fn accepts_uuid_call_id_from_location() {
        let mut headers = HeaderMap::new();
        headers.insert(
            LOCATION,
            HeaderValue::from_static("/v1/realtime/calls/019eb97d-8e9a-7ff3-94b0-ea019babd5d7"),
        );

        let call_id = decode_call_id_from_location(&headers).expect("UUID call id should parse");

        assert_eq!(call_id, "019eb97d-8e9a-7ff3-94b0-ea019babd5d7");
    }
}
