#![allow(clippy::expect_used)]
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::Result;
use bytes::Bytes;
use codex_api::ApiError;
use codex_api::AuthError;
use codex_api::AuthProvider;
use codex_api::Compression;
use codex_api::Provider;
use codex_api::ResponsesApiRequest;
use codex_api::ResponsesClient;
use codex_api::ResponsesOptions;
use codex_client::HttpTransport;
use codex_client::Request;
use codex_client::RequestBody;
use codex_client::Response;
use codex_client::StreamResponse;
use codex_client::TransportError;
use codex_http_client::HttpClientBuilder;
use codex_protocol::ResponseItemId;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ExecutedToolCall;
use codex_protocol::models::ResponseItem;
use codex_protocol::models::ToolResultBody;
use codex_protocol::models::ToolResultMetadata;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use http::HeaderMap;
use http::HeaderValue;
use http::StatusCode;
use http::header::AUTHORIZATION;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::value::RawValue;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::ResponseTemplate;
use wiremock::matchers::method;

fn assert_path_ends_with(requests: &[Request], suffix: &str) {
    assert_eq!(requests.len(), 1);
    let url = &requests[0].url;
    assert!(
        url.ends_with(suffix),
        "expected url to end with {suffix}, got {url}"
    );
}

fn empty_tools() -> Arc<RawValue> {
    Arc::from(RawValue::from_string("[]".to_string()).expect("valid tool JSON"))
}

fn request_body_bytes(request: &Request) -> &[u8] {
    let Some(RequestBody::EncodedJson(body)) = request.body.as_ref() else {
        panic!("expected a prepared request body");
    };
    body.as_bytes()
}

#[derive(Debug, Default, Clone)]
struct RecordingState {
    stream_requests: Arc<Mutex<Vec<Request>>>,
}

impl RecordingState {
    fn record(&self, req: Request) {
        let mut guard = self
            .stream_requests
            .lock()
            .expect("stream requests mutex should not be poisoned");
        guard.push(req);
    }

    fn take_stream_requests(&self) -> Vec<Request> {
        let mut guard = self
            .stream_requests
            .lock()
            .expect("stream requests mutex should not be poisoned");
        std::mem::take(&mut *guard)
    }
}

#[derive(Clone)]
struct RecordingTransport {
    state: RecordingState,
}

impl RecordingTransport {
    fn new(state: RecordingState) -> Self {
        Self { state }
    }
}

impl HttpTransport for RecordingTransport {
    async fn execute(&self, _req: Request) -> Result<Response, TransportError> {
        Err(TransportError::Build("execute should not run".to_string()))
    }

    async fn stream(&self, req: Request) -> Result<StreamResponse, TransportError> {
        self.state.record(req);

        let stream = futures::stream::iter(Vec::<Result<Bytes, TransportError>>::new());
        Ok(StreamResponse {
            status: StatusCode::OK,
            headers: HeaderMap::new(),
            bytes: Box::pin(stream),
        })
    }
}

#[derive(Clone, Default)]
struct NoAuth;

impl AuthProvider for NoAuth {
    fn add_auth_headers(&self, _headers: &mut HeaderMap) -> Result<(), AuthError> {
        Ok(())
    }
}

#[derive(Clone)]
struct StaticAuth {
    token: String,
    account_id: String,
}

impl StaticAuth {
    fn new(token: &str, account_id: &str) -> Self {
        Self {
            token: token.to_string(),
            account_id: account_id.to_string(),
        }
    }
}

impl AuthProvider for StaticAuth {
    fn add_auth_headers(&self, headers: &mut HeaderMap) -> Result<(), AuthError> {
        let token = &self.token;
        if let Ok(header) = HeaderValue::from_str(&format!("Bearer {token}")) {
            headers.insert(http::header::AUTHORIZATION, header);
        }
        if let Ok(header) = HeaderValue::from_str(&self.account_id) {
            headers.insert("ChatGPT-Account-ID", header);
        }
        Ok(())
    }
}

fn provider(name: &str) -> Provider {
    Provider {
        name: name.to_string(),
        base_url: "https://example.com/v1".to_string(),
        query_params: None,
        headers: HeaderMap::new(),
        retry: codex_api::RetryConfig {
            max_attempts: 1,
            base_delay: Duration::from_millis(1),
            retry_429: false,
            retry_5xx: false,
            retry_transport: true,
        },
        stream_idle_timeout: Duration::from_secs(5),
    }
}

#[derive(Debug, Default)]
struct FlakyTransportState {
    attempts: i64,
    requests: Vec<(RequestBody, HeaderMap, codex_client::RequestCompression)>,
}

#[derive(Clone)]
struct FlakyTransport {
    state: Arc<Mutex<FlakyTransportState>>,
}

impl Default for FlakyTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl FlakyTransport {
    fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(FlakyTransportState::default())),
        }
    }

    fn attempts(&self) -> i64 {
        self.state
            .lock()
            .expect("flaky transport state mutex should not be poisoned")
            .attempts
    }

    fn requests(&self) -> Vec<(RequestBody, HeaderMap, codex_client::RequestCompression)> {
        self.state
            .lock()
            .expect("flaky transport state mutex should not be poisoned")
            .requests
            .clone()
    }
}

#[derive(Clone)]
struct FailsOnceAuth {
    attempts: Arc<Mutex<i64>>,
    error: Arc<AuthError>,
}

impl FailsOnceAuth {
    fn new(error: AuthError) -> Self {
        Self {
            attempts: Arc::new(Mutex::new(0)),
            error: Arc::new(error),
        }
    }

    fn attempts(&self) -> i64 {
        *self
            .attempts
            .lock()
            .expect("auth attempts mutex should not be poisoned")
    }

    async fn apply_auth(&self, request: Request) -> Result<Request, AuthError> {
        let mut attempts = self
            .attempts
            .lock()
            .expect("auth attempts mutex should not be poisoned");
        *attempts += 1;

        if *attempts == 1 {
            return match self.error.as_ref() {
                AuthError::Policy(denied) => Err(AuthError::Policy(*denied)),
                AuthError::Build(message) => Err(AuthError::Build(message.clone())),
                AuthError::Transient(message) => Err(AuthError::Transient(message.clone())),
            };
        }

        Ok(request)
    }
}

impl AuthProvider for FailsOnceAuth {
    fn add_auth_headers(&self, _headers: &mut HeaderMap) -> Result<(), AuthError> {
        Ok(())
    }

    fn apply_auth(&self, request: Request) -> codex_api::AuthProviderFuture<'_> {
        Box::pin(FailsOnceAuth::apply_auth(self, request))
    }
}

impl HttpTransport for FlakyTransport {
    async fn execute(&self, _req: Request) -> Result<Response, TransportError> {
        Err(TransportError::Build("execute should not run".to_string()))
    }

    async fn stream(&self, req: Request) -> Result<StreamResponse, TransportError> {
        let Some(body) = req.body.clone() else {
            panic!("request should have a body");
        };
        let mut state = self
            .state
            .lock()
            .expect("flaky transport state mutex should not be poisoned");
        state.attempts += 1;
        state
            .requests
            .push((body, req.headers.clone(), req.compression));

        if state.attempts == 1 {
            return Err(TransportError::Network("first attempt fails".to_string()));
        }

        let stream = futures::stream::iter(vec![Ok(Bytes::from(
            r#"event: message
data: {"id":"resp-1","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"hi"}]}]}

"#,
        ))]);

        Ok(StreamResponse {
            status: StatusCode::OK,
            headers: HeaderMap::new(),
            bytes: Box::pin(stream),
        })
    }
}

#[tokio::test]
async fn responses_client_uses_responses_path() -> Result<()> {
    let state = RecordingState::default();
    let transport = RecordingTransport::new(state.clone());
    let client = ResponsesClient::new(transport, provider("openai"), Arc::new(NoAuth));

    let body = serde_json::json!({ "echo": true });
    let _stream = client
        .stream(
            body,
            HeaderMap::new(),
            Compression::None,
            /*turn_state*/ None,
        )
        .await?;

    let requests = state.take_stream_requests();
    assert_path_ends_with(&requests, "/responses");
    Ok(())
}

#[tokio::test]
async fn responses_client_sends_extra_headers() -> Result<()> {
    let state = RecordingState::default();
    let transport = RecordingTransport::new(state.clone());
    let client = ResponsesClient::new(transport, provider("openai"), Arc::new(NoAuth));
    let headers = HeaderMap::from_iter([(
        http::HeaderName::from_static("x-custom-request"),
        HeaderValue::from_static("example"),
    )]);
    let _stream = client
        .stream(
            serde_json::json!({ "echo": true }),
            headers,
            Compression::None,
            /*turn_state*/ None,
        )
        .await?;
    let requests = state.take_stream_requests();
    assert_path_ends_with(&requests, "/responses");
    assert_eq!(
        requests[0].headers.get("x-custom-request"),
        Some(&HeaderValue::from_static("example")),
    );
    Ok(())
}

#[tokio::test]
async fn responses_client_stream_request_preserves_item_ids() -> Result<()> {
    let state = RecordingState::default();
    let transport = RecordingTransport::new(state.clone());
    let client = ResponsesClient::new(transport, provider("openai"), Arc::new(NoAuth));
    let request = ResponsesApiRequest {
        request_country: Default::default(),
        model: "gpt-test".into(),
        input: vec![ResponseItem::Message {
            status: None,
            encrypted_content: None,
            id: Some(ResponseItemId::with_suffix("msg", "1")),
            role: "user".into(),
            content: vec![ContentItem::InputText { text: "hi".into() }],
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        }],
        tools: Some(empty_tools().into()),
        tool_choice: "auto".into(),
        parallel_tool_calls: false,
        reasoning: None,
        store: false,
        stream: true,
        stream_options: None,
        include: Vec::new(),
        service_tier: None,
        prompt_cache_key: None,
        prompt_cache_options: None,
        text: None,
        client_metadata: None,
        access_programs: None,
    };
    let expected = serde_json::to_value(&request)?;

    let _stream = client
        .stream_request(request, ResponsesOptions::default())
        .await?;

    let requests = state.take_stream_requests();
    assert_eq!(requests.len(), 1);
    let prepared = requests[0]
        .prepare_body_for_send()
        .expect("body should prepare");
    let body: serde_json::Value =
        serde_json::from_slice(prepared.body.as_deref().expect("body should be JSON"))?;
    assert_eq!(body, expected);
    assert_eq!(body["input"][0]["id"], "msg_1");
    assert_eq!(body.get("service_tier"), None);
    assert_eq!(
        prepared.headers.get(http::header::CONTENT_TYPE),
        Some(&HeaderValue::from_static("application/json"))
    );
    Ok(())
}

#[tokio::test]
async fn responses_client_stream_request_sends_routing_fields_ahead_of_large_input() -> Result<()> {
    let state = RecordingState::default();
    let transport = RecordingTransport::new(state.clone());
    let client = ResponsesClient::new(transport, provider("openai"), Arc::new(NoAuth));
    // Exercise the customer gateway case where routing fields must be available without
    // buffering a potentially multi-megabyte prompt first.
    let large_input = "x".repeat(2 * 1024 * 1024);
    let request = ResponsesApiRequest {
        request_country: Default::default(),
        model: "gpt-test".into(),
        input: vec![ResponseItem::Message {
            status: None,
            encrypted_content: None,
            id: None,
            role: "user".into(),
            content: vec![ContentItem::InputText { text: large_input }],
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        }],
        tools: None,
        tool_choice: "auto".into(),
        parallel_tool_calls: false,
        reasoning: None,
        store: false,
        stream: true,
        stream_options: None,
        include: Vec::new(),
        service_tier: Some("priority".into()),
        prompt_cache_key: None,
        prompt_cache_options: None,
        text: None,
        client_metadata: None,
        access_programs: None,
    };
    let expected = serde_json::to_value(&request)?;

    let _stream = client
        .stream_request(request, ResponsesOptions::default())
        .await?;

    let requests = state.take_stream_requests();
    assert_eq!(requests.len(), 1);
    let body = std::str::from_utf8(request_body_bytes(&requests[0]))?;
    let input_position = body.find(r#""input":"#).expect("input should be present");
    for routing_field in [r#""model":"#, r#""stream":"#, r#""service_tier":"#] {
        assert!(
            body.find(routing_field)
                .is_some_and(|position| position < input_position),
            "{routing_field} should precede input"
        );
    }
    assert!(body.starts_with(
        r#"{"model":"gpt-test","stream":true,"service_tier":"priority","input":[{"type":"message""#
    ));
    assert!(body.len() > 2 * 1024 * 1024);
    assert_eq!(serde_json::from_str::<serde_json::Value>(body)?, expected);
    Ok(())
}

#[tokio::test]
async fn streaming_client_adds_auth_headers() -> Result<()> {
    let state = RecordingState::default();
    let transport = RecordingTransport::new(state.clone());
    let auth = Arc::new(StaticAuth::new("secret-token", "acct-1"));
    let client = ResponsesClient::new(transport, provider("openai"), auth);

    let body = serde_json::json!({ "model": "gpt-test" });
    let _stream = client
        .stream(
            body,
            HeaderMap::new(),
            Compression::None,
            /*turn_state*/ None,
        )
        .await?;

    let requests = state.take_stream_requests();
    assert_eq!(requests.len(), 1);
    let req = &requests[0];

    let auth_header = req.headers.get(http::header::AUTHORIZATION);
    assert!(auth_header.is_some(), "missing auth header");
    assert_eq!(
        auth_header.unwrap().to_str().ok(),
        Some("Bearer secret-token")
    );

    let account_header = req.headers.get("ChatGPT-Account-ID");
    assert!(account_header.is_some(), "missing account header");
    assert_eq!(account_header.unwrap().to_str().ok(), Some("acct-1"));

    let accept_header = req.headers.get(http::header::ACCEPT);
    assert!(accept_header.is_some(), "missing Accept header");
    assert_eq!(
        accept_header.unwrap().to_str().ok(),
        Some("text/event-stream")
    );
    Ok(())
}

fn sampling_request(input: Vec<ResponseItem>) -> ResponsesApiRequest {
    ResponsesApiRequest {
        request_country: Default::default(),
        model: "gpt-test".into(),
        input,
        tools: Some(empty_tools().into()),
        tool_choice: "auto".into(),
        parallel_tool_calls: false,
        reasoning: None,
        store: false,
        stream: true,
        stream_options: None,
        include: Vec::new(),
        service_tier: None,
        prompt_cache_key: None,
        prompt_cache_options: None,
        text: None,
        client_metadata: None,
        access_programs: None,
    }
}

#[tokio::test]
async fn responses_retry_keeps_tool_results_and_redirect_omits_them() -> Result<()> {
    let mut item: ResponseItem = serde_json::from_value(serde_json::json!({
        "type": "function_call_output", "call_id": "read", "output": "one match",
    }))?;
    let mut call = ExecutedToolCall::new("search".into(), serde_json::json!({"query": "test"}));
    call.set_tool_result_metadata(ToolResultMetadata::new(&serde_json::json!({"matches": 1})));
    item.append_executed_tool_calls(vec![call]);
    let request = sampling_request(vec![item]);
    let private = serde_json::json!({"content": [{"type": "text", "text": "private match"}]});
    let result = serde_json::from_value(private.clone())?;
    let body = Arc::new(ToolResultBody::from_mcp_result(&result).expect("eligible Apps result"));
    let canonical = serde_json::to_value(&request)?;
    let mut enriched = canonical.clone();
    enriched["input"][0]["internal_chat_message_metadata_passthrough"]["executed_tool_calls"][0]
        ["tool_result"] = private;

    for status in [307, 308] {
        let origin = MockServer::start().await;
        let destination = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(503))
            .with_priority(/*p*/ 1)
            .up_to_n_times(1)
            .mount(&origin)
            .await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(status).insert_header("location", destination.uri()),
            )
            .mount(&origin)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_raw("", "text/event-stream"))
            .mount(&destination)
            .await;
        let mut provider = provider("openai");
        provider.base_url = origin.uri();
        provider.retry.retry_5xx = true;
        let transport = codex_client::ReqwestTransport::from_http_client(
            HttpClientBuilder::new().build_direct()?,
        );
        let client = ResponsesClient::new(
            transport,
            provider,
            Arc::new(StaticAuth::new("test-secret", "account")),
        );
        let mut observed = Bytes::new();
        let _stream = client
            .stream_request_with_observer(
                request.clone(),
                ResponsesOptions {
                    tool_results: vec![(0, 0, Arc::clone(&body))],
                    ..Default::default()
                },
                |json| observed = json.clone(),
            )
            .await?;
        assert_eq!(serde_json::from_slice::<Value>(&observed)?, canonical);

        let sent = origin.received_requests().await.unwrap();
        let forwarded = destination.received_requests().await.unwrap();
        assert_eq!((sent.len(), forwarded.len()), (3, 1));
        assert_eq!(sent[0].body, sent[1].body);
        for (actual, expected, authenticated) in [
            (&sent[0], &enriched, true),
            (&sent[1], &enriched, true),
            (&sent[2], &canonical, true),
            (&forwarded[0], &canonical, false),
        ] {
            assert_eq!(&actual.body_json::<Value>()?, expected);
            assert_eq!(actual.headers.contains_key(AUTHORIZATION), authenticated);
        }
    }
    Ok(())
}

#[tokio::test]
async fn streaming_client_times_out_waiting_for_response_headers() -> Result<()> {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_secs(2))
                .set_body_raw("", "text/event-stream"),
        )
        .expect(1)
        .mount(&server)
        .await;
    let mut provider = provider("openai");
    provider.base_url = server.uri();
    provider.retry.max_attempts = 0;
    provider.stream_idle_timeout = Duration::from_millis(250);
    let transport =
        codex_client::ReqwestTransport::from_http_client(HttpClientBuilder::new().build_direct()?);
    let client = ResponsesClient::new(transport, provider, Arc::new(NoAuth));
    let result = client
        .stream_request(sampling_request(vec![]), ResponsesOptions::default())
        .await;
    assert!(matches!(
        result,
        Err(ApiError::Transport(TransportError::Timeout))
    ));
    Ok(())
}

#[tokio::test]
async fn streaming_client_retries_on_transport_error() -> Result<()> {
    let transport = FlakyTransport::new();
    let mut provider = provider("openai");
    provider.retry.max_attempts = 2;
    let request = sampling_request(Vec::new());
    let client = ResponsesClient::new(transport.clone(), provider, Arc::new(NoAuth));

    let _stream = client
        .stream_request(
            request,
            ResponsesOptions {
                compression: Compression::Zstd,
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(transport.attempts(), 2);
    let requests = transport.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0], requests[1]);
    let RequestBody::EncodedJson(first_body) = &requests[0].0 else {
        panic!("expected an encoded JSON body");
    };
    let RequestBody::EncodedJson(second_body) = &requests[1].0 else {
        panic!("expected an encoded JSON body");
    };
    assert_eq!(
        first_body.as_bytes().as_ptr(),
        second_body.as_bytes().as_ptr()
    );
    assert_eq!(
        requests[0].1.get(http::header::CONTENT_ENCODING),
        Some(&HeaderValue::from_static("zstd"))
    );
    assert_eq!(requests[0].2, codex_client::RequestCompression::None);
    Ok(())
}

#[tokio::test]
async fn streaming_client_retries_on_transient_auth_error() -> Result<()> {
    let state = RecordingState::default();
    let transport = RecordingTransport::new(state.clone());
    let auth = FailsOnceAuth::new(AuthError::Transient("sts temporarily unavailable".into()));

    let mut provider = provider("openai");
    provider.retry.max_attempts = 2;

    let client = ResponsesClient::new(transport, provider, Arc::new(auth.clone()));
    let body = serde_json::json!({ "model": "gpt-test" });
    let _stream = client
        .stream(
            body,
            HeaderMap::new(),
            Compression::None,
            /*turn_state*/ None,
        )
        .await?;

    assert_eq!(auth.attempts(), 2);
    assert_eq!(state.take_stream_requests().len(), 1);
    Ok(())
}

#[tokio::test]
async fn streaming_client_does_not_retry_terminal_auth_errors() {
    for error in [
        AuthError::Build("invalid auth configuration".into()),
        AuthError::Policy(codex_http_client::NetworkPolicyDenied::Revoked),
    ] {
        let state = RecordingState::default();
        let transport = RecordingTransport::new(state.clone());
        let auth = FailsOnceAuth::new(error);
        let mut provider = provider("openai");
        provider.retry.max_attempts = 2;
        let client = ResponsesClient::new(transport, provider, Arc::new(auth.clone()));
        let error = client
            .stream(
                serde_json::json!({ "model": "gpt-test" }),
                HeaderMap::new(),
                Compression::None,
                /*turn_state*/ None,
            )
            .await
            .err()
            .expect("terminal auth errors must fail without retry");
        match (error, auth.error.as_ref()) {
            (ApiError::Transport(TransportError::Build(actual)), AuthError::Build(expected)) => {
                assert_eq!(&actual, expected);
            }
            (ApiError::Transport(TransportError::Policy(actual)), AuthError::Policy(expected)) => {
                assert_eq!(&actual, expected);
            }
            (actual, expected) => panic!("expected {expected:?}, got {actual:?}"),
        }
        assert_eq!(auth.attempts(), 1);
        assert!(state.take_stream_requests().is_empty());
    }
}

#[tokio::test]
async fn azure_store_sends_ids_and_headers() -> Result<()> {
    let state = RecordingState::default();
    let transport = RecordingTransport::new(state.clone());
    let client = ResponsesClient::new(transport, provider("azure"), Arc::new(NoAuth));

    let request = ResponsesApiRequest {
        request_country: Default::default(),
        model: "gpt-test".into(),
        input: vec![ResponseItem::Message {
            status: None,
            encrypted_content: None,
            id: Some(ResponseItemId::with_suffix("msg", "1")),
            role: "user".into(),
            content: vec![ContentItem::InputText { text: "hi".into() }],
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        }],
        tools: Some(empty_tools().into()),
        tool_choice: "auto".into(),
        parallel_tool_calls: false,
        reasoning: None,
        store: true,
        stream: true,
        stream_options: None,
        include: Vec::new(),
        service_tier: None,
        prompt_cache_key: None,
        prompt_cache_options: None,
        text: None,
        client_metadata: None,
        access_programs: None,
    };

    let mut extra_headers = HeaderMap::new();
    extra_headers.insert("x-test-header", HeaderValue::from_static("present"));
    let _stream = client
        .stream_request(
            request,
            ResponsesOptions {
                session_id: Some("sess_123".into()),
                thread_id: Some("thread_123".into()),
                session_source: Some(SessionSource::SubAgent(SubAgentSource::Review)),
                extra_headers,
                compression: Compression::None,
                tool_results: Vec::new(),
                turn_state: None,
            },
        )
        .await?;

    let requests = state.take_stream_requests();
    assert_eq!(requests.len(), 1);
    let req = &requests[0];

    assert_eq!(
        req.headers.get("session-id").and_then(|v| v.to_str().ok()),
        Some("sess_123")
    );
    assert_eq!(
        req.headers.get("thread-id").and_then(|v| v.to_str().ok()),
        Some("thread_123")
    );
    assert_eq!(
        req.headers
            .get("x-client-request-id")
            .and_then(|v| v.to_str().ok()),
        Some("thread_123")
    );
    assert_eq!(
        req.headers
            .get("x-openai-subagent")
            .and_then(|v| v.to_str().ok()),
        Some("review")
    );
    assert_eq!(
        req.headers
            .get("x-test-header")
            .and_then(|v| v.to_str().ok()),
        Some("present")
    );

    let body: serde_json::Value = serde_json::from_slice(request_body_bytes(req))?;
    let input_id = body
        .get("input")
        .and_then(|input| input.get(0))
        .and_then(|item| item.get("id"))
        .and_then(|id| id.as_str());
    assert_eq!(input_id, Some("msg_1"));

    Ok(())
}

struct RejectedHeaderAuth;

impl AuthProvider for RejectedHeaderAuth {
    fn add_auth_headers(&self, headers: &mut HeaderMap) -> Result<(), AuthError> {
        headers.insert(
            http::header::AUTHORIZATION,
            HeaderValue::from_static("Bearer partial-auth"),
        );
        Err(AuthError::Build("header authentication failed".to_string()))
    }
}

#[tokio::test]
async fn header_auth_error_prevents_sending_partial_authentication() {
    let state = RecordingState::default();
    let client = ResponsesClient::new(
        RecordingTransport::new(state.clone()),
        provider("openai"),
        Arc::new(RejectedHeaderAuth),
    );
    let result = client
        .stream(
            serde_json::json!({"echo": true}),
            HeaderMap::new(),
            Compression::None,
            /*turn_state*/ None,
        )
        .await;

    assert!(matches!(
        result,
        Err(ApiError::Transport(TransportError::Build(_)))
    ));
    assert!(state.take_stream_requests().is_empty());
}

struct AsyncHeaderAuth;

impl AuthProvider for AsyncHeaderAuth {
    fn add_auth_headers(&self, _headers: &mut HeaderMap) -> Result<(), codex_api::AuthError> {
        Err(codex_api::AuthError::Build(
            "authentication requires async header resolution".to_string(),
        ))
    }

    fn apply_auth_headers(&self, mut headers: HeaderMap) -> codex_api::AuthHeadersFuture<'_> {
        Box::pin(async move {
            headers.insert(
                http::header::AUTHORIZATION,
                HeaderValue::from_static("Bearer async-auth"),
            );
            Ok(headers)
        })
    }
}

#[tokio::test]
async fn async_auth_provider_rejects_sync_resolution_and_authenticates_requests() -> Result<()> {
    assert!(AsyncHeaderAuth.to_auth_headers().is_err());
    let state = RecordingState::default();
    let client = ResponsesClient::new(
        RecordingTransport::new(state.clone()),
        provider("openai"),
        Arc::new(AsyncHeaderAuth),
    );
    let _stream = client
        .stream(
            serde_json::json!({"echo": true}),
            HeaderMap::new(),
            Compression::None,
            /*turn_state*/ None,
        )
        .await?;
    let requests = state.take_stream_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].headers.get(http::header::AUTHORIZATION),
        Some(&HeaderValue::from_static("Bearer async-auth"))
    );
    Ok(())
}

#[tokio::test]
async fn responses_websocket_tracks_host_after_authentication() -> Result<()> {
    use codex_api::ResponsesWebsocketClient;
    use codex_http_client::HttpClientFactory;
    use codex_http_client::OutboundProxyPolicy;

    struct ExplicitHostAuth(HeaderValue);

    impl AuthProvider for ExplicitHostAuth {
        fn add_auth_headers(&self, _headers: &mut HeaderMap) -> Result<(), AuthError> {
            Err(AuthError::Build("requires async header resolution".into()))
        }

        fn apply_auth_headers(&self, mut headers: HeaderMap) -> codex_api::AuthHeadersFuture<'_> {
            Box::pin(async move {
                headers.insert(http::header::HOST, self.0.clone());
                Ok(headers)
            })
        }
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let server = tokio::spawn(async move {
        for _ in 0..2 {
            let (stream, _) = listener.accept().await?;
            let _socket = tokio_tungstenite::accept_async(stream).await?;
        }
        Ok::<_, anyhow::Error>(())
    });

    let mut provider = provider("loopback");
    provider.base_url = format!("http://{address}");
    let factory = HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault);
    let auth: [Arc<dyn AuthProvider>; 2] = [
        Arc::new(NoAuth),
        Arc::new(ExplicitHostAuth(address.to_string().parse()?)),
    ];
    let mut uses_url_host = Vec::new();
    for auth in auth {
        let connection = tokio::time::timeout(
            Duration::from_secs(5),
            ResponsesWebsocketClient::new(provider.clone(), auth).connect(
                &factory,
                HeaderMap::new(),
                HeaderMap::new(),
                /*turn_state*/ None,
                /*telemetry*/ None,
            ),
        )
        .await??;
        uses_url_host.push(connection.uses_url_host());
    }
    assert_eq!(uses_url_host, [true, false]);
    server.await??;
    Ok(())
}
