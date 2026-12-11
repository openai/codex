//! Test which WebSocket closes switch the session to HTTP.

use crate::suite::compact::REMOTE_V2_SUMMARY;
use crate::suite::compact::remote_v2_compaction_response;
use anyhow::Result;
use codex_protocol::protocol::Op;
use core_test_support::responses;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_response_created;
use core_test_support::responses::sse;
use core_test_support::skip_if_no_network;
use core_test_support::test_codex::test_codex;
use core_test_support::wait_for_successful_turn;
use futures::SinkExt;
use futures::StreamExt;
use pretty_assertions::assert_eq;
use serde_json::Value;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::Request;
use tokio_tungstenite::tungstenite::handshake::server::Response;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

const TURN_STATE_HEADER: &str = "x-codex-turn-state";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Rejection {
    Oversized,
    OversizedCompaction,
    AdvertisedLimit,
    OversizedWarmup,
    AfterModelMetadata,
    AfterRateLimits,
    AfterResponseCreated,
    GoingAway,
    Restart,
}

struct GenerationRequest {
    socket: SocketAddr,
    body: Value,
}

/// Transient closes can retry. A classifier rejection ends the turn and the next turn uses WebSocket.
#[test_case::test_case(Rejection::AdvertisedLimit, 0, 1; "advertised_limit_skips_websocket_upload")]
#[test_case::test_case(Rejection::Oversized, 1, 1; "size_rejection_before_any_text")]
#[test_case::test_case(Rejection::OversizedCompaction, 1, 1; "compaction_invalidates_outstanding_prewarm")]
#[test_case::test_case(Rejection::OversizedWarmup, 0, 1; "size_rejection_during_prewarm")]
#[test_case::test_case(Rejection::AfterModelMetadata, 2, 0; "size_close_after_model_metadata")]
#[test_case::test_case(Rejection::AfterRateLimits, 2, 0; "size_close_after_rate_limits")]
#[test_case::test_case(Rejection::AfterResponseCreated, 2, 0; "size_close_after_response_created")]
#[test_case::test_case(Rejection::GoingAway, 2, 0; "ordinary_close")]
#[test_case::test_case(Rejection::Restart, 1, 1; "recovery_after_service_restart")]
#[tokio::test]
async fn retry_transport(
    rejection: Rejection,
    expected_ws_generations: usize,
    expected_posts: usize,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let http = responses::start_mock_server().await;
    let http_response = if rejection == Rejection::OversizedCompaction {
        remote_v2_compaction_response()
    } else {
        sse(vec![ev_response_created("http"), ev_completed("http")])
    };
    responses::mount_sse_once(&http, http_response).await;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let base_url = format!("http://{}/v1", listener.local_addr()?);
    let http_address = *http.address();
    let generations = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&generations);
    let (warmup_tx, mut warmup_rx) = watch::channel(None);
    let mut server = JoinSet::new();
    server.spawn(async move {
        let mut connections = JoinSet::new();
        while let Ok((stream, _)) = listener.accept().await {
            connections.spawn(serve_connection(
                stream,
                http_address,
                Arc::clone(&captured),
                warmup_tx.clone(),
                rejection,
            ));
        }
    });

    let mut builder = test_codex()
        .with_thread_extension(super::fallback_metrics())
        .with_config(move |config| {
            config.model_provider.base_url = Some(base_url);
            config.model_provider.supports_websockets = true;
            config.model_provider.stream_max_retries = Some(
                if matches!(
                    rejection,
                    Rejection::Restart | Rejection::OversizedCompaction
                ) {
                    0
                } else {
                    1
                },
            );
            config.model_provider.request_max_retries = Some(0);
        });
    let test = builder.build_with_auto_env(&http).await?;
    if matches!(
        rejection,
        Rejection::Oversized | Rejection::OversizedCompaction | Rejection::OversizedWarmup
    ) {
        tokio::time::timeout(Duration::from_secs(10), warmup_rx.changed()).await??;
    }
    let startup_socket = if rejection == Rejection::OversizedCompaction {
        // Leave startup's socket open while /compact falls back on a different connection.
        let socket = warmup_rx.borrow().expect("startup prewarm");
        test.codex.submit(Op::Compact).await?;
        wait_for_successful_turn(&test.codex).await;
        Some(socket)
    } else {
        test.submit_turn("first").await?;
        None
    };
    assert_eq!(
        generations.lock().expect("requests").len(),
        expected_ws_generations
    );
    if expected_posts == 1 && rejection != Rejection::Restart {
        super::assert_fallback_metric(&test, "websocket_message_too_large", "none");
    }
    if matches!(
        rejection,
        Rejection::Oversized | Rejection::OversizedCompaction | Rejection::Restart
    ) {
        tokio::time::pause();
        tokio::time::advance(Duration::from_mins(5)).await;
        tokio::time::resume();
        test.submit_turn("second").await?;
        test.submit_turn("third").await?;
        let requests = generations.lock().expect("requests");
        let [initial, recovered, next] = requests.as_slice() else {
            panic!("expected three generations, got {}", requests.len());
        };
        assert!(recovered.body["previous_response_id"].is_null());
        assert_eq!(
            recovered.body["client_metadata"][TURN_STATE_HEADER],
            Value::Null
        );
        let replay = recovered.body["input"].as_array().expect("replayed input");
        let prompts: &[&str] = if let Some(startup) = startup_socket {
            assert_ne!(initial.socket, startup);
            assert_ne!(
                recovered.socket, startup,
                "recovery reused the startup socket"
            );
            assert!(replay.iter().any(|item| item["type"] == "compaction"
                && item["encrypted_content"] == REMOTE_V2_SUMMARY));
            &["second"]
        } else {
            &["first", "second"]
        };
        for &prompt in prompts {
            assert!(
                replay
                    .iter()
                    .any(|item| item["content"][0]["text"] == prompt)
            );
        }
        assert_eq!(next.socket, recovered.socket);
        assert_eq!(next.body["previous_response_id"], "generation");
    }
    let posts = responses::received_responses_requests(&http).await;
    assert_eq!(posts.len(), expected_posts);
    if rejection == Rejection::Oversized {
        // The HTTP retry still belongs to the turn that adopted a valid warmup.
        assert_eq!(
            posts[0].header(TURN_STATE_HEADER).as_deref(),
            Some("startup-route")
        );
    }
    Ok(())
}

async fn serve_connection(
    mut stream: TcpStream,
    http_address: SocketAddr,
    generations: Arc<Mutex<Vec<GenerationRequest>>>,
    warmup_tx: watch::Sender<Option<SocketAddr>>,
    rejection: Rejection,
) -> Result<()> {
    let mut method = [0];
    stream.peek(&mut method).await?;
    if method == *b"P" {
        let mut upstream = TcpStream::connect(http_address).await?;
        tokio::io::copy_bidirectional(&mut stream, &mut upstream).await?;
        return Ok(());
    }
    let peer = stream.peer_addr()?;
    let mut socket =
        tokio_tungstenite::accept_hdr_async(stream, |_: &Request, mut res: Response| {
            if rejection == Rejection::AdvertisedLimit {
                res.headers_mut().insert(
                    "x-codex-websocket-max-message-bytes",
                    http::HeaderValue::from_static("1"),
                );
            }
            Ok(res)
        })
        .await?;
    while let Some(message) = socket.next().await.transpose()? {
        let Message::Text(text) = message else {
            continue;
        };
        let request: Value = serde_json::from_str(&text)?;
        let warmup = request["generate"] == false;
        let reject = if warmup {
            if matches!(
                rejection,
                Rejection::Oversized | Rejection::OversizedCompaction
            ) {
                let metadata = serde_json::json!({
                    "type": "response.metadata",
                    "headers": {(TURN_STATE_HEADER): "startup-route"},
                });
                socket.send(Message::text(metadata.to_string())).await?;
            }
            warmup_tx.send_replace(Some(peer));
            rejection == Rejection::OversizedWarmup
        } else {
            let mut requests = generations.lock().expect("requests");
            requests.push(GenerationRequest {
                socket: peer,
                body: request,
            });
            requests.len() == 1
        };
        if reject {
            let event = match rejection {
                Rejection::AfterModelMetadata => Some(serde_json::json!({
                    "type": "codex.response.metadata",
                    "headers": {"openai-model": "test-model"}
                })),
                Rejection::AfterRateLimits => Some(serde_json::json!({
                    "type": "codex.rate_limits",
                    "rate_limits": {"primary": {"used_percent": 1.0}}
                })),
                Rejection::AfterResponseCreated => Some(ev_response_created("started")),
                _ => None,
            };
            if let Some(event) = event {
                socket.send(Message::text(event.to_string())).await?;
            }
            let code = match rejection {
                Rejection::GoingAway => CloseCode::Away,
                Rejection::Restart => CloseCode::Restart,
                _ => CloseCode::Size,
            };
            socket
                .close(Some(CloseFrame {
                    code,
                    reason: "".into(),
                }))
                .await?;
            break;
        }
        let id = if warmup { "warmup" } else { "generation" };
        for event in [ev_response_created(id), ev_completed(id)] {
            socket.send(Message::text(event.to_string())).await?;
        }
    }
    Ok(())
}
