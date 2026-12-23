//! Exercises native HTTP/2 framing, metadata, trailers and cancellation with synthetic data.
use super::*;
use bytes::Bytes;
use codex_http_client::HttpClientBuilder;
use codex_http_client::OutboundProxyPolicy;
use http_body_util::BodyExt;
use http_body_util::StreamBody;
use hyper::body::Frame;
use hyper::service::service_fn;
use hyper_util::rt::TokioExecutor;
use hyper_util::rt::TokioIo;
use pretty_assertions::assert_eq;
use prost::Message;
use std::convert::Infallible;
use std::net::SocketAddr;
use tokio::sync::mpsc;
use tonic::body::Body;
use tower::ServiceExt;

struct Fixture {
    client: Client,
    requests: mpsc::UnboundedReceiver<(http::request::Parts, Bytes)>,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}
async fn fixture(response: http::Response<Body>) -> Fixture {
    fixture_responses(vec![response]).await
}
async fn fixture_responses(responses: Vec<http::Response<Body>>) -> Fixture {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let (sender, requests) = mpsc::unbounded_channel();
    let responses = std::sync::Arc::new(std::sync::Mutex::new(std::collections::VecDeque::from(
        responses,
    )));
    let task = tokio::spawn(async move {
        let mut connections = tokio::task::JoinSet::new();
        loop {
            let (socket, peer) = listener.accept().await.unwrap();
            let sender = sender.clone();
            let responses = responses.clone();
            let service = service_fn(move |request: http::Request<hyper::body::Incoming>| {
                let sender = sender.clone();
                let response = responses.lock().unwrap().pop_front().unwrap();
                async move {
                    let (mut parts, body) = request.into_parts();
                    parts.extensions.insert(peer);
                    sender
                        .send((parts, body.collect().await.unwrap().to_bytes()))
                        .unwrap();
                    Ok::<_, Infallible>(response)
                }
            });
            connections.spawn(
                hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                    .serve_connection(TokioIo::new(socket), service),
            );
        }
    });
    let client = Client::new(
        &HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
        &endpoint,
        Credentials::new("synthetic-token", "synthetic-account").unwrap(),
    )
    .unwrap();
    Fixture {
        client,
        requests,
        task,
    }
}
fn frame(payload: &[u8]) -> Bytes {
    let mut bytes = vec![0];
    bytes.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    bytes.extend_from_slice(payload);
    bytes.into()
}
fn response(messages: Vec<Bytes>, status: tonic::Status) -> http::Response<Body> {
    response_with_trailers(messages, status.into_http::<Body>().into_parts().0.headers)
}
fn response_with_trailers(messages: Vec<Bytes>, trailers: http::HeaderMap) -> http::Response<Body> {
    let frames = messages
        .into_iter()
        .map(Frame::data)
        .chain([Frame::trailers(trailers)]);
    http::Response::builder()
        .header("content-type", "application/grpc")
        .body(Body::new(StreamBody::new(futures::stream::iter(
            frames.map(Ok::<_, Infallible>),
        ))))
        .unwrap()
}
async fn assert_request(fixture: &mut Fixture, method: &str, expected: &[u8]) -> SocketAddr {
    let (parts, body) = tokio::time::timeout(Duration::from_secs(5), fixture.requests.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(parts.method, http::Method::POST);
    assert_eq!(parts.version, http::Version::HTTP_2);
    assert_eq!(
        parts.uri.path(),
        format!("/oaiproto.codex_app_server_backend.ThreadService/{method}")
    );
    assert_eq!(parts.headers["authorization"], "Bearer synthetic-token");
    assert_eq!(parts.headers["chatgpt-account-id"], "synthetic-account");
    assert_eq!(parts.headers["content-type"], "application/grpc");
    assert!(!parts.headers.contains_key("grpc-timeout"));
    assert_eq!(body, frame(expected));
    *parts.extensions.get::<SocketAddr>().unwrap()
}
#[tokio::test]
async fn fork_recognizes_an_explicit_archived_source_rejection() {
    let status = tonic::Status::with_details(tonic::Code::FailedPrecondition, "archived",
        Bytes::from_static(b"\x12\x33\x2a\x31\x0a\x1e\x0a\x09errorType\x12\x11\x1a\x0fthread_archived\x0a\x0f\x0a\x08threadId\x12\x03\x1a\x01a"));
    let server = fixture(response(vec![], status)).await;
    assert!(
        matches!(server.client.fork_thread("a", /*last_turn_id*/ None).await,
            Err(MutationError::ThreadArchived { thread_id }) if thread_id == "a"
        )
    );
}

#[tokio::test]
async fn fork_defers_computer_startup_and_checks_the_child_of_the_inclusive_turn() {
    let acknowledgments = [
        b"\x12\x0c\x5a\x03src\x72\x05child",
        b"\x12\x0c\x5a\x03bad\x72\x05child",
    ];
    let replies = acknowledgments.map(|ack| response(vec![frame(ack)], tonic::Status::ok("")));
    let mut fixture = fixture_responses(replies.into()).await;
    let child = fixture.client.fork_thread("src", Some("turn".into())).await;
    assert_eq!(child.unwrap(), "child");
    let config = b"\x32\x1a\xaa\x01\x17\x0a\x15\x0a\x11deferred_executor\x10\x01";
    let expected = [b"\x0a\x03src\x12\x04turn".as_slice(), config].concat();
    assert_request(&mut fixture, "Fork", &expected).await;
    let mismatch = fixture
        .client
        .fork_thread("src", /*last_turn_id*/ None)
        .await;
    assert!(matches!(
        mismatch,
        Err(MutationError::OutcomeUnknown(Error::InvalidResponse))
    ));
    let expected = [b"\x0a\x03src".as_slice(), config].concat();
    assert_request(&mut fixture, "Fork", &expected).await;
    assert!(fixture.requests.try_recv().is_err());
}

#[tokio::test]
async fn activation_sends_only_identity_and_excludes_turns() {
    let mut fixture = fixture(response(vec![frame(&[])], tonic::Status::ok(""))).await;
    assert!(matches!(
        fixture.client.activate("t").await,
        Err(MutationError::OutcomeUnknown(Error::InvalidResponse))
    ));
    // exclude_turns=true (field 7), thread_id="t" (field 18).
    assert_request(&mut fixture, "UpdateConfig", &[56, 1, 0x92, 1, 1, b't']).await;
}

#[tokio::test]
async fn feedback_shares_history_once_and_requires_a_valid_receipt() {
    let id = "1234567890abcdef1234567890abcdef";
    let mut fixture = fixture_responses(vec![
        response(
            vec![frame(format!("\x0a\x20{id}").as_bytes())],
            tonic::Status::ok(""),
        ),
        response(vec![frame(&[])], tonic::Status::ok("")),
    ])
    .await;
    assert_eq!(
        fixture
            .client
            .upload_feedback_with_history("t", "bug", Some("note"))
            .await
            .unwrap(),
        id
    );
    assert_request(
        &mut fixture,
        "UploadFeedback",
        b"\x0a\x01t\x12\x03bug\x1a\x04note\x20\x01\x2a\x02v1",
    )
    .await;
    assert!(matches!(
        fixture
            .client
            .upload_feedback_with_history("u", "bug", /*reason*/ None)
            .await,
        Err(MutationError::OutcomeUnknown(Error::InvalidResponse))
    ));
    assert_request(
        &mut fixture,
        "UploadFeedback",
        b"\x0a\x01u\x12\x03bug\x20\x01\x2a\x02v1",
    )
    .await;
    assert!(fixture.requests.try_recv().is_err());
}

#[tokio::test]
async fn archive_addresses_the_requested_thread_and_requires_acknowledgment() {
    let mut fixture = fixture_responses(vec![
        response(vec![frame(&[])], tonic::Status::ok("")),
        response(
            vec![frame(&[])],
            tonic::Status::permission_denied("synthetic denial"),
        ),
    ])
    .await;

    fixture.client.archive_thread("t").await.unwrap();
    assert_request(&mut fixture, "ArchiveThread", b"\x0a\x01t").await;

    let error = fixture.client.archive_thread("u").await.unwrap_err();
    let MutationError::OutcomeUnknown(Error::Rpc(status)) = error else {
        panic!("expected a remote archive failure");
    };
    assert_eq!(status.code, tonic::Code::PermissionDenied as i32);
    assert_request(&mut fixture, "ArchiveThread", b"\x0a\x01u").await;
    assert!(fixture.requests.try_recv().is_err());
}

#[tokio::test]
async fn rename_sends_the_thread_and_title_and_requires_acknowledgment() {
    let mut fixture = fixture_responses(vec![
        response(vec![frame(&[])], tonic::Status::ok("")),
        response(
            vec![frame(&[])],
            tonic::Status::permission_denied("synthetic denial"),
        ),
    ])
    .await;

    fixture.client.set_thread_name("t", "New").await.unwrap();
    assert_request(&mut fixture, "SetThreadName", b"\x0a\x01t\x12\x03New").await;

    let error = fixture
        .client
        .set_thread_name("u", "Other")
        .await
        .unwrap_err();
    let MutationError::OutcomeUnknown(Error::Rpc(status)) = error else {
        panic!("expected a remote rename failure");
    };
    assert_eq!(status.code, tonic::Code::PermissionDenied as i32);
    assert_request(&mut fixture, "SetThreadName", b"\x0a\x01u\x12\x05Other").await;
    assert!(fixture.requests.try_recv().is_err());
}

#[tokio::test]
async fn reads_a_saved_name_without_attaching_to_the_thread() {
    let mut fixture = fixture_responses(vec![
        response(
            vec![frame(b"\x0a\x09\x72\x01t\x8a\x01\x03New")],
            tonic::Status::ok(""),
        ),
        response(vec![frame(b"\x0a\x03\x72\x01u")], tonic::Status::ok("")),
    ])
    .await;
    assert_eq!(
        fixture.client.read_thread_name("t").await.unwrap(),
        Some("New".to_string())
    );
    assert_request(&mut fixture, "ReadThread", b"\x0a\x01t").await;
    assert_eq!(fixture.client.read_thread_name("u").await.unwrap(), None);
    assert_request(&mut fixture, "ReadThread", b"\x0a\x01u").await;
}

#[tokio::test]
async fn activation_preserves_native_settings_and_thread_metadata() {
    // Native Thread fields encoded independently of the client's wire types.
    let thread_base: &[u8] = &[
        0x22, 1, b'v', // cli_version (4)
        0x28, 1, // created_at (5)
        0x32, 1, b'/', // cwd (6)
        0x48, 0, // ephemeral (9)
        0x72, 1, b't', // id (14)
        0x82, 1, 1, b'p', // model_provider (16)
        0xaa, 1, 0, // preview (21)
        0xda, 1, 1, b's', // session_id (27)
        0xe2, 1, 2, 8, 99, // source (28): future simple value
        0xea, 1, 2, 0x12, 0, // status (29): idle
        0xfa, 1, 0, // turns (31): empty
        0x80, 2, 2, // updated_at (32)
    ];
    let encode_response = |mode: u8, daybreak: Option<bool>, approval: u8| {
        let mut thread = thread_base.to_vec();
        if let Some(enabled) = daybreak {
            thread.extend_from_slice(&[0x38, u8::from(enabled)]); // daybreak_enabled (7)
        }
        // Settings has developer_instructions (1), model (2), and reasoning_effort (3).
        let settings = Bytes::from_static(if mode == 1 {
            b"\x0a\x01d\x12\x01m\x1a\x04high"
        } else {
            b"\x12\x01m"
        });
        let mut collaboration_mode = vec![8, mode];
        prost::encoding::bytes::encode(/* settings */ 2, &settings, &mut collaboration_mode);
        let mut response_bytes = vec![0x12, 2, 8, approval, 0x18, 1]; // approval and reviewer
        prost::encoding::bytes::encode(
            /* collaboration_mode */ 4,
            &collaboration_mode,
            &mut response_bytes,
        );
        // instruction_sources (8) wraps repeated string values (1).
        response_bytes.extend_from_slice(b"\x42\x0c\x0a\x0a/AGENTS.md");
        response_bytes.extend_from_slice(&[
            0x2a, 1, b'/', // cwd (5)
            0x52, 1, b'm', // model (10)
            0x5a, 1, b'p', // model_provider (11)
            0x6a, 4, b'h', b'i', b'g', b'h', // reasoning_effort (13)
            0x7a, 4, 0x12, 2, 8, 1, // sandbox (15): read-only with network access
        ]);
        prost::encoding::bytes::encode(/* thread */ 17, &thread, &mut response_bytes);
        (response_bytes, thread)
    };

    // Activation retains stricter runtime requirements than stored list metadata.
    for (session_id, model_provider) in [("", "p"), ("s", "")] {
        let (response_bytes, _) = encode_response(1, Some(true), 2);
        let mut settings =
            crate::activation_wire::UpdateConfigResponse::decode(Bytes::from(response_bytes))
                .unwrap();
        let mut thread =
            crate::activation_wire::Thread::decode(settings.thread.take().unwrap()).unwrap();
        thread.session_id = Some(session_id.into());
        thread.model_provider = Some(model_provider.into());
        settings.thread = Some(thread.encode_to_vec().into());
        assert!(matches!(
            ThreadActivation::from_settings(settings),
            Err(Error::InvalidResponse)
        ));
    }

    for (mode, daybreak) in [(1, Some(true)), (2, Some(false)), (2, None)] {
        let (response_bytes, thread) = encode_response(mode, daybreak, 2);
        let mut server = fixture(response(
            vec![frame(&response_bytes)],
            tonic::Status::ok(""),
        ))
        .await;
        let activation = server.client.activate("t").await.unwrap();
        assert_eq!(activation.thread.protobuf().as_ref(), thread.as_slice());
        assert_eq!(
            (
                activation.model.as_str(),
                activation.reasoning_effort.as_deref()
            ),
            ("m", Some("high")),
        );
        let json = serde_json::to_value(&activation).unwrap();
        assert_eq!(json["thread"]["source"], "unknown");
        assert_eq!(
            json["thread"].get("daybreakEnabled"),
            Some(&serde_json::json!(daybreak))
        );
        assert_eq!(
            json["instructionSources"],
            serde_json::json!(["/AGENTS.md"])
        );
        assert_eq!(json["approvalPolicy"], "on-request");
        assert_eq!(json["approvalsReviewer"], "user");
        assert_eq!(
            json["sandbox"],
            serde_json::json!({"type": "readOnly", "networkAccess": true})
        );
        assert_eq!(
            json["collaborationMode"],
            serde_json::json!({
                "mode": if mode == 1 { "plan" } else { "default" },
                "settings": {
                    "model": "m",
                    "developer_instructions": if mode == 1 { Some("d") } else { None },
                    "reasoning_effort": if mode == 1 { Some("high") } else { None }
                }
            })
        );
        assert_request(&mut server, "UpdateConfig", &[56, 1, 0x92, 1, 1, b't']).await;
        assert!(server.requests.try_recv().is_err());
    }

    // Unknown security policy must remain an error, never a default.
    let (response_bytes, _) = encode_response(1, Some(true), 99);
    let mut server = fixture(response(
        vec![frame(&response_bytes)],
        tonic::Status::ok(""),
    ))
    .await;
    assert!(matches!(
        server.client.activate("t").await,
        Err(MutationError::OutcomeUnknown(Error::UnsupportedResponse(
            "approval policy"
        )))
    ));
    assert_request(&mut server, "UpdateConfig", &[56, 1, 0x92, 1, 1, b't']).await;
    assert!(server.requests.try_recv().is_err());
}

// Native Prewarm serviceName (24) is persisted as the Cloud thread originator.
const PREWARM_CLOUD_SERVICE_NAME: &[u8] = b"\xc2\x01\x0bcodex_cloud";

// Native Prewarm pluginsMcp (28) with productSku (1) set to "codex".
const PREWARM_CODEX_PLUGINS: &[u8] = b"\xe2\x01\x07\x0a\x05codex";

#[tokio::test]
async fn prewarm_defers_readiness_for_explicit_environments() {
    let mut fixture = fixture_responses(vec![
        response(vec![frame(&[])], tonic::Status::ok("")),
        response(vec![frame(&[])], tonic::Status::ok("")),
        response(vec![frame(&[])], tonic::Status::ok("")),
    ])
    .await;

    assert!(matches!(
        fixture
            .client
            .prewarm_thread_with_service_name(
                /*model*/ None,
                /*model_provider*/ None,
                /*environment*/ None,
                Some("codex_cloud".into()),
                Some("high".into()),
            )
            .await,
        Err(Error::InvalidResponse)
    ));
    let expected = [
        b"\x2a\x06\x52\x04high".as_slice(),
        b"\x52\x04\x0a\x02\x0a\x00",
        PREWARM_CLOUD_SERVICE_NAME,
        PREWARM_CODEX_PLUGINS,
    ]
    .concat();
    assert_request(&mut fixture, "Prewarm", &expected).await;

    assert!(matches!(
        fixture
            .client
            .prewarm_thread_with_service_name(
                /*model*/ None,
                /*model_provider*/ None,
                Some(EnvironmentSelection::Project(ProjectEnvironment {
                    name: "App".to_owned(),
                    cwd: Some("/workspace/acme/app".to_owned()),
                    origin_urls: vec![
                        "git@github.com:acme/app.git".to_owned(),
                        "https://github.com/acme/lib.git".to_owned(),
                    ],
                })),
                Some("codex_cloud".into()),
                /*effort*/ None,
            )
            .await,
        Err(Error::InvalidResponse)
    ));
    let expected = [
        b"\x52\x73\x0a\x71\x0a\x6f\x0a\x0d" as &[u8],
        b"asenvcfg_base",
        b"\x12\x13/workspace/acme/app",
        b"\x1a\x49\x0a\x42\x0a\x1d\x2a\x1b",
        b"git@github.com:acme/app.git",
        b"\x0a\x21\x2a\x1f",
        b"https://github.com/acme/lib.git",
        b"\x12\x03App",
        PREWARM_CLOUD_SERVICE_NAME,
        PREWARM_CODEX_PLUGINS,
        b"\xe8\x01\x01",
    ]
    .concat();
    assert_request(&mut fixture, "Prewarm", &expected).await;

    assert!(matches!(
        fixture
            .client
            .prewarm_thread_with_service_name(
                /*model*/ None,
                /*model_provider*/ None,
                Some(EnvironmentSelection::Saved("ws~asenvcfg_saved".to_owned())),
                Some("codex_cloud".into()),
                /*effort*/ None,
            )
            .await,
        Err(Error::InvalidResponse)
    ));
    let expected = [
        b"\x52\x17\x0a\x15\x0a\x13\x0a\x11ws~asenvcfg_saved".as_slice(),
        PREWARM_CLOUD_SERVICE_NAME,
        PREWARM_CODEX_PLUGINS,
        b"\xe8\x01\x01",
    ]
    .concat();
    assert_request(&mut fixture, "Prewarm", &expected).await;
}

#[tokio::test]
async fn environment_file_preview_bounds_the_download_and_keeps_failures_private() {
    let response = |status, bytes: &'static [u8]| {
        http::Response::builder()
            .status(status)
            .body(Body::new(http_body_util::Full::new(Bytes::from_static(
                bytes,
            ))))
            .unwrap()
    };
    let mut fixture = fixture_responses(vec![
        response(200, b"data"),
        response(200, b"large"),
        response(403, b"private error"),
    ])
    .await;
    let read = || {
        fixture.client.read_environment_file(
            "vm/A",
            "file:///workspace",
            "file:///workspace/test%20%23%3F.md",
            /*max_bytes*/ 4,
        )
    };
    assert_eq!(read().await.unwrap(), b"data");
    let (parts, body) = fixture.requests.recv().await.unwrap();
    assert_eq!(parts.method, http::Method::GET);
    assert_eq!(parts.uri.path(), "/v1/environments/vm%2FA/file");
    assert_eq!(
        parts.uri.query(),
        Some(
            "root=file%3A%2F%2F%2Fworkspace&path=file%3A%2F%2F%2Fworkspace%2Ftest%2520%2523%253F.md"
        )
    );
    assert_eq!(parts.headers["chatgpt-account-id"], "synthetic-account");
    assert_eq!(parts.headers["authorization"], "Bearer synthetic-token");
    assert_eq!(parts.headers["x-openai-product-sku"], "codex");
    assert!(body.is_empty());
    assert!(matches!(read().await, Err(Error::FilePreviewTooLarge)));
    assert!(matches!(read().await, Err(Error::FilePreviewUnavailable)));
}

#[tokio::test]
async fn saved_environment_catalog_follows_each_scope_cursor() {
    let mut fixture = fixture_responses(
        [
            br#"{"data":[{"id":"asenvcfg_base","name":"Default","status":"ready"}],"nextCursor":"a+b"}"#.as_slice(),
            br#"{"data":[{"id":"asenvcfg_setup","name":"Setup Rust","status":"ready","latestReadyVersionId":"v1","versionRevision":1},{"id":"asenvcfg_personal","name":"Personal Rust","status":"ready","latestReadyVersionId":"v1","versionRevision":2},{"id":"draft","name":"Draft","status":"draft"},{"id":"archived","name":"Archived","status":"archived","latestReadyVersionId":"old"},{"id":"unready","name":"Unready","status":"ready"}],"nextCursor":null}"#,
            br#"{"data":[{"id":"asenvcfg_personal","name":"Personal Rust","status":"ready","latestReadyVersionId":"v1","versionRevision":2},{"id":"ws~asenvcfg_saved","name":"Team Rust","status":"pending","latestReadyVersionId":"v1","versionRevision":2}],"nextCursor":null}"#,
        ]
        .into_iter()
        .map(|body| {
            http::Response::new(Body::new(http_body_util::Full::new(Bytes::from_static(
                body,
            ))))
        })
        .collect(),
    )
    .await;
    assert_eq!(
        fixture.client.list_saved_environments().await.unwrap(),
        vec![
            SavedEnvironment {
                id: "asenvcfg_personal".into(),
                name: "Personal Rust".into(),
                workspace_shared: false,
            },
            SavedEnvironment {
                id: "ws~asenvcfg_saved".into(),
                name: "Team Rust".into(),
                workspace_shared: true,
            },
        ]
    );

    for query in [
        "scope=user&limit=100&omitDraft=true",
        "scope=user&limit=100&omitDraft=true&cursor=a%2Bb",
        "scope=workspace&limit=100&omitDraft=true",
    ] {
        let (parts, body) = fixture.requests.recv().await.unwrap();
        assert_eq!(parts.method, http::Method::GET);
        assert_eq!(parts.uri.path(), "/v2/environment-configs");
        assert_eq!(parts.uri.query(), Some(query));
        assert_eq!(parts.headers["chatgpt-account-id"], "synthetic-account");
        assert_eq!(parts.headers["x-openai-product-sku"], "codex");
        assert!(body.is_empty());
    }
}

#[tokio::test]
async fn prewarm_uses_managed_defaults_and_preserves_resolved_settings() {
    // PrewarmThread uses Thread field numbers but omits turns entirely.
    let thread = Bytes::from_static(&[
        0x22, 1, b'v', // cli_version (4)
        0x28, 1, // created_at (5)
        0x32, 1, b'/', // cwd (6)
        0x48, 0, // ephemeral (9)
        0x72, 1, b't', // id (14)
        0x82, 1, 1, b'p', // model_provider (16)
        0xaa, 1, 0, // preview (21)
        0xda, 1, 1, b's', // session_id (27)
        0xe2, 1, 2, 8, 1, // source (28): cli
        0xea, 1, 2, 0x12, 0, // status (29): idle
        0x80, 2, 2, // updated_at (32)
        0xa0, 6, 7, // unknown field (100)
    ]);
    let native_thread = [b"\xfa\x01\x00".as_slice(), thread.as_ref()].concat(); // empty turns (31)
    // The settings use different field numbers in Prewarm and UpdateConfig.
    let fields = [
        (1, 1, b"\x0a\x01e\x12\x01i".as_slice()), // active permission profile
        (2, 2, b"\x08\x02".as_slice()),           // on-request approval
        (4, 5, b"/".as_slice()),                  // cwd
        (7, 10, b"m".as_slice()),                 // model
        (8, 11, b"p".as_slice()),                 // provider
        (10, 13, b"high".as_slice()),             // reasoning effort
        (11, 14, b"\x0a\x01/".as_slice()),        // workspace roots
        (12, 15, b"\x12\x02\x08\x01".as_slice()), // read-only sandbox
        (13, 16, b"\x0a\x04fast".as_slice()),     // service tier
    ];
    let mut prewarm = vec![0x18, 1]; // approvals reviewer (3): user
    let mut activation = prewarm.clone();
    for (prewarm_tag, activation_tag, bytes) in fields {
        prost::encoding::bytes::encode(prewarm_tag, &bytes.to_vec(), &mut prewarm);
        prost::encoding::bytes::encode(activation_tag, &bytes.to_vec(), &mut activation);
    }
    prost::encoding::bytes::encode(/* tag */ 14, &thread, &mut prewarm);
    prost::encoding::bytes::encode(/* tag */ 17, &native_thread, &mut activation);
    let mut server = fixture_responses(vec![
        response(vec![frame(&activation)], tonic::Status::ok("")),
        response(vec![frame(&prewarm)], tonic::Status::ok("")),
        response(vec![frame(&prewarm)], tonic::Status::ok("")),
        http::Response::builder()
            .header("content-type", "application/grpc")
            .header("grpc-status", "0")
            .body(Body::new(http_body_util::Full::new(frame(&prewarm))))
            .unwrap(),
    ])
    .await;
    let expected = server.client.activate("t").await.unwrap();
    assert_request(&mut server, "UpdateConfig", &[56, 1, 0x92, 1, 1, b't']).await;
    for (model, model_provider, mut request) in [
        (None, None, vec![0x52, 4, 0x0a, 2, 0x0a, 0]),
        (
            Some("m".to_owned()),
            Some("p".to_owned()),
            vec![0x52, 4, 0x0a, 2, 0x0a, 0, 0x7a, 1, b'm', 0x82, 1, 1, b'p'],
        ),
    ] {
        let actual = server
            .client
            .prewarm_default_thread(model, model_provider)
            .await
            .unwrap();
        assert_eq!(
            serde_json::to_value(&actual).unwrap(),
            serde_json::to_value(&expected).unwrap()
        );
        assert_eq!(actual.thread.protobuf().as_ref(), native_thread.as_slice());
        // Exactly one default managed selection with Codex Apps.
        request.extend_from_slice(PREWARM_CODEX_PLUGINS);
        assert_request(&mut server, "Prewarm", &request).await;
        assert!(server.requests.try_recv().is_err());
    }

    // The same settings cannot confirm thread creation without a final status.
    let expected = [
        b"\x52\x04\x0a\x02\x0a\x00".as_slice(),
        PREWARM_CODEX_PLUGINS,
    ]
    .concat();
    let source = server.client.http.current();
    assert!(matches!(
        server
            .client
            .prewarm_default_thread(/*model*/ None, /*model_provider*/ None)
            .await,
        Err(Error::InvalidResponse)
    ));
    assert!(!Arc::ptr_eq(&source, &server.client.http.current()));
    assert_request(&mut server, "Prewarm", &expected).await;
    assert!(server.requests.try_recv().is_err());

    // Missing authoritative policy must fail rather than supplying local defaults.
    let mut missing_sandbox = vec![0x18, 1];
    for (tag, _, bytes) in fields {
        if tag != 12 {
            prost::encoding::bytes::encode(tag, &bytes.to_vec(), &mut missing_sandbox);
        }
    }
    prost::encoding::bytes::encode(/* tag */ 14, &thread, &mut missing_sandbox);
    let mut server = fixture(response(
        vec![frame(&missing_sandbox)],
        tonic::Status::ok(""),
    ))
    .await;
    assert!(matches!(
        server
            .client
            .prewarm_default_thread(/*model*/ None, /*model_provider*/ None)
            .await,
        Err(Error::InvalidResponse)
    ));
    assert_request(&mut server, "Prewarm", &expected).await;
    assert!(server.requests.try_recv().is_err());
}

#[tokio::test]
async fn resume_sends_protobuf_and_preserves_admission_flags() {
    for wait in [false, true] {
        let mut fixture = fixture(response(vec![frame(&[])], tonic::Status::ok(""))).await;
        fixture
            .client
            .resume(&ResumeRequest {
                thread_id: "t".into(),
                wait,
                shared_access: true,
            })
            .await
            .unwrap();
        // Independent protobuf wire fixtures, not the client's encoder.
        let expected: &[u8] = if wait {
            &[10, 1, b't', 16, 1, 24, 1]
        } else {
            &[10, 1, b't', 24, 1]
        };
        assert_request(&mut fixture, "Resume", expected).await;
    }
}
#[tokio::test]
async fn attach_preserves_opaque_events_and_native_error_details() {
    let secret = Bytes::from_static(b"private-error-details");
    let status = tonic::Status::with_details(
        tonic::Code::PermissionDenied,
        "private-message",
        secret.clone(),
    );
    let data = [frame(&[10, 3, 10, 1, b'n']), frame(&[18, 3, 10, 1, b'r'])].concat();
    let large = vec![b'x'; 256 * 1024];
    let burst = frame(
        &wire::AttachResponse {
            event: Some(wire::Payload::ServerRequest(large.clone().into())),
        }
        .encode_to_vec(),
    );
    let fragmented = data.iter().map(|b| Bytes::from(vec![*b]));
    let mut fixture = fixture_responses(vec![
        response(
            fragmented.chain(std::iter::repeat_n(burst, 16)).collect(),
            status,
        ),
        response(vec![frame(&[0x0a, 0x00])], tonic::Status::ok("")),
    ])
    .await;
    let mut events = fixture.client.attach("t").await.unwrap();
    assert_request(&mut fixture, "Attach", &[10, 1, b't']).await;
    let notification = events.next().await.unwrap().unwrap();
    assert_eq!(format!("{notification:?}"), "Notification([redacted])");
    let Event::Notification(bytes) = notification else {
        panic!("notification expected")
    };
    assert_eq!(bytes.as_ref(), &[10, 1, b'n']);
    let Event::ServerRequest(bytes) = events.next().await.unwrap().unwrap() else {
        panic!("server request expected")
    };
    assert_eq!(bytes.as_ref(), &[10, 1, b'r']);
    // History completes with several megabytes still unread on the Attach body.
    let request = ListItemsRequest {
        thread_id: "t".into(),
        turn_id: None,
        page: HistoryQuery::default(),
    };
    let history = fixture.client.list_items(&request);
    assert!(
        tokio::time::timeout(Duration::from_secs(5), history)
            .await
            .unwrap()
            .unwrap()
            .data
            .is_empty()
    );
    for _ in 0..16 {
        let Event::ServerRequest(bytes) = events.next().await.unwrap().unwrap() else {
            panic!("burst event expected")
        };
        assert_eq!(bytes.as_ref(), large.as_slice());
    }
    let error = events.next().await.unwrap().unwrap_err();
    assert!(!format!("{error:?} {error}").contains("private"));
    let Error::Rpc(status) = error else {
        panic!("native status expected")
    };
    assert_eq!(
        (status.code, status.message, status.details),
        (7, "private-message".into(), secret)
    );
    assert!(events.next().await.is_none());
}
#[tokio::test]
async fn successful_stream_ends_and_bad_frames_terminate() {
    let fixture = fixture(response(vec![], tonic::Status::ok(""))).await;
    assert!(
        fixture
            .client
            .attach("t")
            .await
            .unwrap()
            .next()
            .await
            .is_none()
    );
    for message in [
        frame(&[]),
        frame(&[10, 99]),
        Bytes::from_static(&[0, 4, 0, 0, 1]),
    ] {
        let fixture = self::fixture(response(vec![message], tonic::Status::ok(""))).await;
        let mut stream = fixture.client.attach("t").await.unwrap();
        assert!(stream.next().await.unwrap().is_err());
        assert!(stream.next().await.is_none());
    }
}

#[tokio::test]
async fn matching_initial_and_final_ok_preserve_the_read_and_connection() {
    let mut reply = response(vec![frame(b"\x0a\x03\x72\x01t")], tonic::Status::ok(""));
    reply
        .headers_mut()
        .insert("grpc-status", http::HeaderValue::from_static("0"));
    let mut server = fixture(reply).await;
    let source = server.client.http.current();
    assert_eq!(server.client.read_thread_name("t").await.unwrap(), None);
    assert!(Arc::ptr_eq(&source, &server.client.http.current()));
    assert_request(&mut server, "ReadThread", b"\x0a\x01t").await;
}

fn malformed_header() -> http::Response<Body> {
    http::Response::builder()
        .header("content-type", "application/grpc")
        .header("grpc-status", "invalid")
        .body(Body::empty())
        .unwrap()
}

#[tokio::test]
async fn only_malformed_status_retries_a_read_once_on_a_new_connection() {
    let header = |status| {
        http::Response::builder()
            .header("content-type", "application/grpc")
            .header("grpc-status", status)
    };
    let payload = frame(b"\x0a\x03\x72\x01t");
    let body = || Body::new(http_body_util::Full::new(payload.clone()));
    let denied = response(vec![payload.clone()], tonic::Status::permission_denied(""));
    let bad_unknown = header("2")
        .header("grpc-message", "%FF")
        .body(Body::empty())
        .unwrap();
    let bad_trailers = bad_unknown.headers().clone();
    let mut server = fixture_responses(vec![
        header("0").body(body()).unwrap(),
        header("2")
            .header("grpc-message", "known%20error")
            .body(Body::empty())
            .unwrap(),
        bad_unknown,
        response_with_trailers(vec![], bad_trailers),
        malformed_header(),
        header("0")
            .header("grpc-status-details-bin", "!!!")
            .body(Body::empty())
            .unwrap(),
        header("0")
            .header("grpc-message", "%FF")
            .body(body())
            .unwrap(),
        header("0").body(denied.into_body()).unwrap(),
        header("7").body(Body::empty()).unwrap(),
    ])
    .await;
    assert_eq!(server.client.read_thread_name("t").await.unwrap(), None);
    let first = assert_request(&mut server, "ReadThread", b"\x0a\x01t").await;
    // A real UNKNOWN uses the original connection. Each pair of corrupt replies
    // exhausts one read. The final denial must remain available for the next call.
    let mut peers = Vec::new();
    for (expected, attempts) in [(2, 1), (2, 2), (2, 2), (2, 2), (7, 1)] {
        let Error::Rpc(status) = server.client.read_thread_name("t").await.unwrap_err() else {
            panic!("expected RPC error");
        };
        assert_eq!(status.code, expected);
        for _ in 0..attempts {
            peers.push(assert_request(&mut server, "ReadThread", b"\x0a\x01t").await);
        }
    }
    assert_eq!(first, peers[0]);
    assert_eq!(peers[0], peers[1]);
    assert!(peers[1..].windows(2).all(|p| p[0] != p[1]));
}

#[tokio::test]
async fn malformed_status_diagnostics_preserve_only_correlation_ids_and_shape() {
    struct Log(Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for Log {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let log = Arc::new(std::sync::Mutex::new(Vec::new()));
    let writer = Arc::clone(&log);
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || Log(Arc::clone(&writer)))
        .with_ansi(false)
        .without_time()
        .with_max_level(tracing::Level::WARN)
        .finish();
    // A parallel test can reach the warning first without a subscriber.
    // Keep two dispatchers alive so tracing checks interest on each thread.
    let _interest_cache_guard =
        tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let _guard = tracing::subscriber::set_default(subscriber);

    let mut trailers = http::HeaderMap::new();
    trailers.insert("grpc-status", http::HeaderValue::from_static("0, 0"));
    trailers.insert(
        "grpc-message",
        http::HeaderValue::from_static("message-secret"),
    );
    trailers.insert(
        "x-request-id",
        http::HeaderValue::from_static("req_0123456789abcdef0123456789abcdef"),
    );
    let mut first = response_with_trailers(vec![], trailers);
    first.headers_mut().insert(
        "cf-ray",
        http::HeaderValue::from_static("0123456789abcdef-SJC"),
    );
    first.headers_mut().insert(
        "x-request-id",
        http::HeaderValue::from_static("Bearer id-secret"),
    );
    let second = http::Response::builder()
        .header("content-type", "application/grpc")
        .header("grpc-status", "status-secret")
        .header("x-request-id", "12345678-1234-1234-1234-123456789abc")
        .header("x-request-id", "req-fedcba9876543210abcdef0123456789")
        .header("x-ms-request-id", "fedcba9876543210fedcba9876543210")
        .header("cf-ray", "deadbeefdeadbeef")
        .header("set-cookie", "cookie-secret")
        .body(Body::empty())
        .unwrap();
    // Poll this stream's invalid trailers only after ReadThread changes sockets.
    let late = response_with_trailers(
        vec![frame(&[10, 3, 10, 1, b'n'])],
        malformed_header().into_parts().0.headers,
    );
    let server = fixture_responses(vec![
        late,
        response(vec![], tonic::Status::unknown("server-secret")),
        first,
        second,
    ])
    .await;
    let mut stream = server.client.attach("t").await.unwrap();
    assert!(stream.next().await.unwrap().is_ok());
    for _ in 0..2 {
        assert!(server.client.read_thread_name("t").await.is_err());
    }
    assert!(stream.next().await.unwrap().is_err());

    let logs = String::from_utf8(log.lock().unwrap().clone()).unwrap();
    let events = logs
        .lines()
        .filter(|line| line.contains("malformed Cloud gRPC status"))
        .collect::<Vec<_>>();
    assert_eq!(events.len(), 3, "{logs}");
    assert!(events[0].contains("location=\"trailers\""));
    assert!(events[0].contains("contains_comma"));
    assert!(events[0].contains("invalid_status"));
    assert!(events[0].contains("status_bytes=4"));
    assert!(events[0].contains("0123456789abcdef-SJC"));
    assert!(events[0].contains("req_0123456789abcdef0123456789abcdef"));
    assert!(events[1].contains("location=\"headers\""));
    assert!(events[1].contains("non_numeric"));
    assert!(events[1].contains("req-fedcba9876543210abcdef0123456789"));
    let connection = |i: usize| {
        events[i]
            .split_whitespace()
            .find_map(|field| field.strip_prefix("connection_id="))
            .unwrap()
    };
    assert!(events[0].contains("ReadThread"));
    assert!(events[2].contains("Attach"));
    assert_ne!(connection(0), connection(1));
    assert_eq!(connection(0), connection(2));
    for forbidden in [
        "secret",
        "0, 0",
        "12345678-1234-1234-1234-123456789abc",
        "fedcba9876543210fedcba9876543210",
        "deadbeefdeadbeef",
        "synthetic-token",
        "synthetic-account",
        "127.0.0.1",
    ] {
        assert!(!logs.contains(forbidden), "{logs}");
    }
}

#[tokio::test]
async fn malformed_attach_status_retries_before_delivering_events() {
    let trailers = malformed_header().into_parts().0.headers;
    for failure in [malformed_header(), response_with_trailers(vec![], trailers)] {
        let expect_trailer = !failure.headers().contains_key("grpc-status");
        let ok = response(vec![frame(b"\x0a\x03\x0a\x01n")], tonic::Status::ok(""));
        let mut server = fixture_responses(vec![failure, ok]).await;
        // Buffer trailers before tonic sees the headers, independent of TCP framing.
        let (tx, mut polled) = mpsc::unbounded_channel();
        let transport = server.client.http.transport();
        let ready = transport.and_then(move |reply: http::Response<Body>| {
            let tx = tx.clone();
            async move {
                let (parts, body) = reply.into_parts();
                let frames = body.collect().await.unwrap().map_frame(move |frame| {
                    tx.send(frame.is_trailers()).unwrap();
                    frame
                });
                Ok(http::Response::from_parts(parts, Body::new(frames)))
            }
        });
        let origin = server.client.model_catalog_url.join("/").unwrap();
        server.client.grpc =
            Grpc::with_origin(Transport::new(ready), origin.as_str().parse().unwrap());
        let mut stream = server.client.attach("t").await.unwrap();
        assert_eq!(polled.try_recv().unwrap(), expect_trailer);
        let first = assert_request(&mut server, "Attach", b"\x0a\x01t").await;
        let retry = assert_request(&mut server, "Attach", b"\x0a\x01t").await;
        assert_ne!(first, retry);
        assert!(matches!(
            stream.next().await,
            Some(Ok(Event::Notification(bytes))) if bytes == b"\x0a\x01n"[..]
        ));
        assert!(stream.next().await.is_none());
    }
}

#[tokio::test]
async fn malformed_status_does_not_repeat_thread_creation_or_activation() {
    // One spare response makes even a fourth request observable by the fixture.
    let mut server = fixture_responses((0..4).map(|_| malformed_header()).collect()).await;
    let client = &server.client;
    let request = ResumeRequest {
        thread_id: "t".into(),
        ..Default::default()
    };
    let prepared = client
        .prewarm_default_thread(/*model*/ None, /*model_provider*/ None)
        .await;
    let resumed = client.resume(&request).await;
    let Err(MutationError::OutcomeUnknown(activated)) = client.activate("t").await else {
        panic!("expected an unconfirmed activation");
    };
    for error in [prepared.unwrap_err(), resumed.unwrap_err(), activated] {
        assert!(matches!(error, Error::Rpc(RpcStatus { code: 2, .. })));
    }
    let prewarm = [
        b"\x52\x04\x0a\x02\x0a\x00".as_slice(),
        PREWARM_CODEX_PLUGINS,
    ]
    .concat();
    assert_request(&mut server, "Prewarm", &prewarm).await;
    assert_request(&mut server, "Resume", b"\x0a\x01t").await;
    assert_request(&mut server, "UpdateConfig", &[56, 1, 0x92, 1, 1, b't']).await;
    assert!(server.requests.try_recv().is_err());
}

#[tokio::test]
async fn dropping_a_retried_read_cancels_the_replacement_request() {
    let (sender, dropped) = tokio::sync::oneshot::channel::<()>();
    let stream = async_stream::stream! {
        let _sender = sender;
        yield Ok::<_, Infallible>(Frame::data(frame(b"\x0a\x03\x72\x01t")));
        std::future::pending::<()>().await;
    };
    let mut server = fixture_responses(vec![
        malformed_header(),
        http::Response::builder()
            .header("content-type", "application/grpc")
            .body(Body::new(StreamBody::new(stream)))
            .unwrap(),
    ])
    .await;
    let client = server.client.clone();
    tokio::select! {
        result = client.read_thread_name("t") => panic!("completed before trailers: {result:?}"),
        _ = async {
            assert_request(&mut server, "ReadThread", b"\x0a\x01t").await;
            assert_request(&mut server, "ReadThread", b"\x0a\x01t").await;
        } => {}
    }
    let cancelled = tokio::time::timeout(Duration::from_secs(5), dropped).await;
    assert!(cancelled.unwrap().is_err());
    assert!(server.requests.try_recv().is_err());
}

#[tokio::test]
async fn unary_checks_status_trailers_and_preserves_details() {
    let fixture = fixture(response(
        vec![frame(&[])],
        tonic::Status::with_details(
            tonic::Code::Unavailable,
            "secret",
            Bytes::from_static(b"details"),
        ),
    ))
    .await;
    let error = fixture
        .client
        .resume(&ResumeRequest {
            thread_id: "t".into(),
            wait: false,
            shared_access: false,
        })
        .await
        .unwrap_err();
    let Error::Rpc(status) = error else {
        panic!("RPC status expected")
    };
    assert_eq!(
        (status.code, status.details),
        (14, Bytes::from_static(b"details"))
    );
}
#[tokio::test]
async fn dropping_attachment_cancels_idle_response() {
    let (sender, dropped) = tokio::sync::oneshot::channel::<()>();
    let stream = async_stream::stream! {
        let _sender = sender;
        yield Ok::<_, Infallible>(Frame::data(frame(&[10, 0])));
        std::future::pending::<()>().await;
    };
    let fixture = fixture(
        http::Response::builder()
            .header("content-type", "application/grpc")
            .body(Body::new(StreamBody::new(stream)))
            .unwrap(),
    )
    .await;
    let mut events = fixture.client.attach("t").await.unwrap();
    events.next().await.unwrap().unwrap();
    drop(events);
    assert!(
        tokio::time::timeout(Duration::from_secs(5), dropped)
            .await
            .unwrap()
            .is_err()
    );
}
#[tokio::test]
async fn redirects_and_http_failures_are_not_followed() {
    for status in [307, 403] {
        let fixture = fixture(
            http::Response::builder()
                .status(status)
                .header("location", "http://127.0.0.1:1/private")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        let error = match fixture.client.attach("t").await {
            Ok(mut stream) => stream.next().await.unwrap().unwrap_err(),
            Err(error) => error,
        };
        assert!(matches!(error, Error::Rpc(_)));
        assert!(!format!("{error:?} {error}").contains("private"));
    }
}
#[test]
fn rejects_unsafe_origins_and_redacts_credentials() {
    for endpoint in [
        "http://example.com",
        "https://user:secret@example.com",
        "https://example.com?token=secret",
        "https://example.com#secret",
        "https://example.com/grpc",
    ] {
        assert!(matches!(
            Client::new(
                &HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
                endpoint,
                Credentials::new("token", "account").unwrap(),
            ),
            Err(Error::InvalidEndpoint)
        ));
    }
    assert!(Credentials::new("secret\nvalue", "account").is_err());
    assert!(
        !format!(
            "{:?}",
            Credentials::new("synthetic-token", "synthetic-account").unwrap()
        )
        .contains("synthetic")
    );
}

#[test]
fn loopback_http_rejects_managed_and_endpoint_restricted_policies() {
    for policy in [
        codex_http_client::NetworkPolicyController::default().policy(),
        codex_http_client::NetworkPolicy::unmanaged().restrict_to_endpoints(Default::default()),
    ] {
        let factory = HttpClientFactory::new(OutboundProxyPolicy::RespectSystemProxy)
            .with_network_policy(policy);
        assert!(matches!(
            Client::new(
                &factory,
                "http://127.0.0.1:1234",
                Credentials::new("token", "account").unwrap(),
            ),
            Err(Error::InvalidEndpoint)
        ));
    }
}

#[tokio::test]
async fn https_advertises_h2_in_tls_client_hello() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = HttpClientBuilder::new()
        .http2_prior_knowledge()
        .build_direct()
        .unwrap();
    let request = client.get(format!("https://{}", listener.local_addr().unwrap()));
    let handshake = async {
        let (socket, _) = listener.accept().await.unwrap();
        let hello = tokio_rustls::LazyConfigAcceptor::new(Default::default(), socket)
            .await
            .unwrap();
        let protocols: Vec<_> = hello
            .client_hello()
            .alpn()
            .into_iter()
            .flatten()
            .map(<[u8]>::to_vec)
            .collect();
        assert_eq!(protocols, vec![b"h2".to_vec()]);
        // Inspect negotiation without trusting a test CA or completing the TLS handshake.
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_, result) = tokio::join!(handshake, request.send());
        assert!(result.is_err());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn https_enforces_unmanaged_endpoint_restrictions_before_connecting() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let factory = HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault).with_network_policy(
        codex_http_client::NetworkPolicy::unmanaged().restrict_to_endpoints(Default::default()),
    );
    let client = Client::new(
        &factory,
        &format!("https://{}", listener.local_addr().unwrap()),
        Credentials::new("token", "account").unwrap(),
    )
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::select! {
            result = client.attach("t") => assert!(result.is_err()),
            _ = listener.accept() => panic!("denied destination was contacted"),
        }
        tokio::select! {
            result = client.attach_realtime(/*refreshed*/ None) => assert!(matches!(result, Err(Error::RealtimeConnect))),
            _ = listener.accept() => panic!("voice connected to a denied destination"),
        }
    })
    .await
    .unwrap();
}
#[path = "transcript_tests.rs"]
mod transcript;

#[tokio::test]
async fn realtime_requires_a_valid_server_clock_sample() {
    for date in [None, Some("invalid date")] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = Client::new(
            &HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
            &format!("http://{}", listener.local_addr().unwrap()),
            Credentials::new("token", "account").unwrap(),
        )
        .unwrap();
        let other = Credentials::new("rotated", "another-account").unwrap();
        assert!(matches!(
            client.attach_realtime(Some(other)).await,
            Err(Error::InvalidCredentials)
        ));
        let server = async {
            let (socket, _) = listener.accept().await.unwrap();
            tokio_tungstenite::accept_hdr_async(
                socket,
                |request: &tokio_tungstenite::tungstenite::handshake::server::Request,
                 mut response: http::Response<()>| {
                    assert_eq!(
                        request.headers()[http::header::AUTHORIZATION],
                        "Bearer rotated"
                    );
                    response.headers_mut().insert(
                        http::header::SEC_WEBSOCKET_PROTOCOL,
                        http::HeaderValue::from_static("codex-app-server"),
                    );
                    if let Some(date) = date {
                        response
                            .headers_mut()
                            .insert(http::header::DATE, http::HeaderValue::from_static(date));
                    }
                    Ok(response)
                },
            )
            .await
            .unwrap();
        };
        let refreshed = Credentials::new("rotated", "account").unwrap();
        let (_, result) = tokio::join!(server, client.attach_realtime(Some(refreshed)));
        assert!(matches!(result, Err(Error::RealtimeClockUnavailable)));
    }
}

#[path = "discovery_tests.rs"]
mod discovery;

#[test]
fn model_catalog_delivery_rejects_a_revoked_account() {
    let controller = codex_http_client::NetworkPolicyController::default();
    let policy = controller.policy();
    assert!(controller.publish(
        policy.revision(),
        codex_http_client::DestinationPolicy::Unrestricted,
    ));
    let factory = HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault)
        .with_network_policy(policy.clone().for_current_account());
    let client = Client::new(
        &factory,
        "https://example.com",
        Credentials::new("synthetic-token", "synthetic-account").unwrap(),
    )
    .unwrap();

    assert!(client.model_catalog_is_current());
    assert!(client.matches_account("synthetic-account"));
    assert!(!client.matches_account("different-account"));
    policy.invalidate();
    assert!(controller.publish(
        policy.revision(),
        codex_http_client::DestinationPolicy::Unrestricted,
    ));
    assert!(!client.model_catalog_is_current());
}
