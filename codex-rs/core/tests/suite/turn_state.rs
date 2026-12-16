#![allow(clippy::unwrap_used)]

use anyhow::Result;
use core_test_support::responses::WebSocketConnectionConfig;
use core_test_support::responses::ev_assistant_message;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_exec_command_call;
use core_test_support::responses::ev_reasoning_item;
use core_test_support::responses::ev_response_created;
use core_test_support::responses::mount_response_sequence;
use core_test_support::responses::sse;
use core_test_support::responses::sse_response;
use core_test_support::responses::start_mock_server;
use core_test_support::responses::start_websocket_server_with_headers;
use core_test_support::skip_if_no_network;
use core_test_support::test_codex::test_codex;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use tokio::net::TcpListener;
use tokio::net::TcpStream;
use tokio::task::JoinSet;

const TURN_STATE_HEADER: &str = "x-codex-turn-state";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn responses_turn_state_persists_within_turn_and_resets_after() -> Result<()> {
    skip_if_no_network!(Ok(()));

    // Isolate trust and proxy settings from the host without changing the test process.
    const CHILD: &str = "CODEX_TEST_HTTP_POOL_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let mut child = tokio::process::Command::new(std::env::current_exe()?);
        child
            .arg("--exact")
            .arg("suite::turn_state::responses_turn_state_persists_within_turn_and_resets_after")
            .env("HTTP_PROXY", "http://127.0.0.1:1")
            .env("HTTPS_PROXY", "http://127.0.0.1:1")
            .env("NO_PROXY", codex_network_proxy::DEFAULT_NO_PROXY_VALUE)
            .env_remove("CODEX_CA_CERTIFICATE")
            .env_remove("SSL_CERT_FILE")
            .env_remove("SSL_CERT_DIR");
        let dir = tempfile::tempdir()?;
        let ca = dir.path().join("ca.pem");
        let certificate = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()])?;
        std::fs::write(&ca, certificate.cert.pem())?;
        for (trust, path, connections) in [
            ("platform", None, 1),
            ("CODEX_CA_CERTIFICATE", Some(std::path::Path::new("")), 1),
            ("CODEX_CA_CERTIFICATE", Some(ca.as_path()), 2),
            ("SSL_CERT_FILE", Some(ca.as_path()), 2),
            ("SSL_CERT_DIR", Some(dir.path()), 2),
        ] {
            if let Some(path) = path {
                child.env(trust, path);
            }
            let output = child.env(CHILD, connections.to_string()).output().await?;
            assert!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "{trust}: {output:?}"
            );
            if path.is_some() {
                child.env_remove(trust);
            }
        }
        // Exercise the default route without explicit HTTP or HTTPS proxy settings.
        // Keep NO_PROXY so the mock stays local on managed machines.
        for name in [
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "http_proxy",
            "https_proxy",
            "all_proxy",
        ] {
            child.env_remove(name);
        }
        let output = child.env(CHILD, "default").output().await?;
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "default route: {output:?}"
        );
        return Ok(());
    }

    let server = start_mock_server().await;
    let call_id = "shell-turn-state";

    let first_response = sse(vec![
        ev_response_created("resp-1"),
        ev_reasoning_item("rsn-1", &["thinking"], &[]),
        ev_exec_command_call(call_id, "echo turn-state"),
        ev_completed("resp-1"),
    ]);
    let second_response = sse(vec![
        ev_response_created("resp-2"),
        ev_assistant_message("msg-1", "done"),
        ev_completed("resp-2"),
    ]);
    let third_response = sse(vec![
        ev_response_created("resp-3"),
        ev_assistant_message("msg-2", "done"),
        ev_completed("resp-3"),
    ]);

    // First response sets turn_state; follow-up request in the same turn should echo it.
    let responses = vec![
        sse_response(first_response).insert_header(TURN_STATE_HEADER, "ts-1"),
        sse_response(second_response),
        // HTTP 200 with a complete body but no response.completed. Wiremock keeps
        // this connection alive, so a retry can get stuck on the same failing peer.
        sse_response(sse(vec![ev_response_created("interrupted")]))
            .insert_header(TURN_STATE_HEADER, "ts-2"),
        sse_response(third_response),
    ];
    let request_log = mount_response_sequence(&server, responses).await;

    // Wiremock omits peer addresses. Count the incoming connections as well as checking
    // each request's headers so we exercise pool reuse and turn isolation together.
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let base_url = format!("http://{}/v1", listener.local_addr()?);
    let upstream = *server.address();
    let connections = Arc::new(AtomicUsize::default());
    let accepted = Arc::clone(&connections);
    let mut proxy = JoinSet::new();
    proxy.spawn(async move {
        let mut streams = JoinSet::new();
        while let Ok((mut incoming, _)) = listener.accept().await {
            accepted.fetch_add(1, Ordering::Relaxed);
            streams.spawn(async move {
                let mut outgoing = TcpStream::connect(upstream).await?;
                tokio::io::copy_bidirectional(&mut incoming, &mut outgoing).await
            });
        }
    });

    let test = test_codex()
        .with_config(move |config| {
            config.respect_system_proxy = false;
            config.model_provider.base_url = Some(base_url);
            config.model_provider.stream_max_retries = Some(1);
        })
        .build_with_auto_env(&server)
        .await?;
    test.submit_turn("run a shell command").await?;
    let expected = std::env::var(CHILD)?;
    let first_turn_connections = match expected.as_str() {
        #[cfg(windows)]
        "default" => 2,
        #[cfg(target_os = "macos")]
        "default" => {
            // A system proxy or unavailable trust settings require a fresh client.
            let factory = codex_http_client::HttpClientFactory::new(
                codex_http_client::OutboundProxyPolicy::ReqwestDefault,
            );
            if factory.reuse_key().await.is_some() {
                1
            } else {
                2
            }
        }
        #[cfg(not(any(target_os = "macos", windows)))]
        "default" => 1,
        value => value.parse::<usize>()?,
    };
    assert_eq!(connections.load(Ordering::Relaxed), first_turn_connections);
    test.submit_turn("second turn").await?;
    // The new turn and its retry must each open a fresh connection.
    assert_eq!(
        connections.load(Ordering::Relaxed),
        first_turn_connections + 2
    );

    let requests = request_log.requests();
    assert_eq!(requests.len(), 4);
    // Initial turn request has no header; follow-up has it; next turn clears it.
    assert_eq!(requests[0].header(TURN_STATE_HEADER), None);
    assert_eq!(
        requests[1].header(TURN_STATE_HEADER),
        Some("ts-1".to_string())
    );
    assert_eq!(requests[2].header(TURN_STATE_HEADER), None);
    assert_eq!(
        requests[3].header(TURN_STATE_HEADER).as_deref(),
        Some("ts-2")
    );

    let parse_turn_id = |header: Option<String>| {
        let value = header?;
        let parsed: Value = serde_json::from_str(&value).ok()?;
        parsed
            .get("turn_id")
            .and_then(Value::as_str)
            .map(str::to_string)
    };

    let first_turn_id = parse_turn_id(requests[0].header("x-codex-turn-metadata"))
        .expect("first request should include turn metadata turn_id");
    let second_turn_id = parse_turn_id(requests[1].header("x-codex-turn-metadata"))
        .expect("follow-up request should include turn metadata turn_id");
    let third_turn_id = parse_turn_id(requests[2].header("x-codex-turn-metadata"))
        .expect("new turn request should include turn metadata turn_id");

    assert_eq!(first_turn_id, second_turn_id);
    assert_ne!(second_turn_id, third_turn_id);

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn websocket_turn_state_persists_within_turn_and_resets_after() -> Result<()> {
    const FIRST_RESPONSE: &str = "resp_11111111111111111111111111111111";
    skip_if_no_network!(Ok(()));

    let server = start_websocket_server_with_headers(vec![WebSocketConnectionConfig {
        requests: vec![
            vec![ev_response_created("warm-1"), ev_completed("warm-1")],
            vec![
                json!({
                    "type": "response.metadata",
                    "headers": {(TURN_STATE_HEADER): "ts-1"},
                }),
                ev_response_created(FIRST_RESPONSE),
                ev_reasoning_item("rsn-1", &["thinking"], &[]),
                ev_exec_command_call("ws-shell-turn-state", "echo websocket"),
                ev_completed(FIRST_RESPONSE),
            ],
            vec![
                ev_response_created("resp-2"),
                ev_assistant_message("msg-1", "done"),
                ev_completed("resp-2"),
            ],
            vec![
                ev_response_created("resp-4"),
                ev_assistant_message("msg-2", "done"),
                ev_completed("resp-4"),
            ],
        ],
        response_headers: Vec::new(),
        accept_delay: None,
        close_after_requests: false,
    }])
    .await;

    let mut builder = test_codex().with_config(|config| {
        config.model_provider.include_internal_metadata = true;
    });
    let test = builder.build_with_websocket_server(&server).await?;
    // Phase 1: startup prewarm uses the connection without generating a response.
    // Wait before submitting a turn, which changes the session's sandbox policy.
    tokio::time::timeout(
        std::time::Duration::from_secs(/*secs*/ 10),
        server.wait_for_request(/*connection_index*/ 0, /*request_index*/ 0),
    )
    .await?;
    // Phase 2: the first turn mints state for its same-turn tool follow-up.
    test.submit_turn("run the echo command").await?;
    // Phase 3: the follow-up replays that state on the same physical connection.
    // Phase 4: the next logical turn reuses the connection but starts with empty state.
    test.submit_turn("start another turn").await?;

    assert_eq!(server.handshakes().len(), 1);
    let requests = server.single_connection();
    assert_eq!(requests.len(), 4);
    let bodies = requests
        .iter()
        .map(core_test_support::responses::WebSocketRequest::body_json)
        .collect::<Vec<_>>();
    assert_eq!(
        bodies
            .iter()
            .map(|body| body["client_metadata"][TURN_STATE_HEADER].clone())
            .collect::<Vec<_>>(),
        vec![json!(null), json!(null), json!("ts-1"), json!(null)]
    );
    let turn_metadata = bodies
        .iter()
        .map(|body| {
            serde_json::from_str::<Value>(
                body["client_metadata"]["x-codex-turn-metadata"]
                    .as_str()
                    .expect("websocket request should include turn metadata"),
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(
        turn_metadata
            .iter()
            .map(|metadata| metadata["request_kind"].clone())
            .collect::<Vec<_>>(),
        vec![
            json!("prewarm"),
            json!("turn"),
            json!("turn"),
            json!("turn"),
        ]
    );
    assert_eq!(bodies[0]["generate"], json!(false));
    assert!(bodies[1..].iter().all(|body| body["generate"].is_null()));
    assert_eq!(
        turn_metadata
            .iter()
            .map(|metadata| metadata["sandbox_mode"].clone())
            .collect::<Vec<_>>(),
        vec![
            json!("read-only"),
            json!("danger-full-access"),
            json!("danger-full-access"),
            json!("danger-full-access"),
        ]
    );
    assert_eq!(
        turn_metadata
            .iter()
            .map(|meta| meta.get("predecessor_response_ids"))
            .collect::<Vec<_>>(),
        [
            None,
            Some(&json!([])),
            Some(&json!([FIRST_RESPONSE])),
            Some(&json!([]))
        ]
    );
    let first_turn_id = turn_metadata[1]["turn_id"]
        .as_str()
        .expect("first turn should include turn_id");
    let follow_up_turn_id = turn_metadata[2]["turn_id"]
        .as_str()
        .expect("same-turn follow-up should include turn_id");
    let next_turn_id = turn_metadata[3]["turn_id"]
        .as_str()
        .expect("next turn should include turn_id");
    assert_eq!(first_turn_id, follow_up_turn_id);
    assert_ne!(follow_up_turn_id, next_turn_id);

    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn websocket_turn_state_is_stable_within_turn() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_websocket_server_with_headers(vec![WebSocketConnectionConfig {
        requests: vec![
            vec![
                json!({
                    "type": "response.metadata",
                    "headers": {(TURN_STATE_HEADER): "ts-1"},
                }),
                ev_response_created("resp-1"),
                ev_exec_command_call("ws-shell-1", "echo one"),
                ev_completed("resp-1"),
            ],
            vec![
                json!({
                    "type": "response.metadata",
                    "headers": {(TURN_STATE_HEADER): "ts-2"},
                }),
                ev_response_created("resp-2"),
                ev_exec_command_call("ws-shell-2", "echo two"),
                ev_completed("resp-2"),
            ],
            vec![
                ev_response_created("resp-3"),
                ev_assistant_message("msg-1", "done"),
                ev_completed("resp-3"),
            ],
        ],
        response_headers: Vec::new(),
        accept_delay: None,
        close_after_requests: false,
    }])
    .await;
    let mut builder = test_codex();
    let test = builder.build_with_websocket_server(&server).await?;

    // Phase 1: the initial request starts empty and receives the first metadata value.
    // Phase 2: the first tool follow-up replays it and ignores a later value.
    // Phase 3: the second follow-up sends the original value on the same connection.
    test.submit_turn("run two echo commands").await?;

    assert_eq!(server.handshakes().len(), 1);
    let requests = server.single_connection();
    assert_eq!(requests.len(), 3);
    assert_eq!(
        requests
            .iter()
            .map(|request| request.body_json()["client_metadata"][TURN_STATE_HEADER].clone())
            .collect::<Vec<_>>(),
        vec![json!(null), json!("ts-1"), json!("ts-1")]
    );

    server.shutdown().await;
    Ok(())
}
