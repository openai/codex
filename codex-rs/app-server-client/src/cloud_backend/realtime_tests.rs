#![cfg(test)]

//! Verifies calls on the unsubscribed Cloud socket alongside native text Attach.

use super::*;
use codex_http_client::HttpClientFactory;
use codex_http_client::OutboundProxyPolicy;
use futures::SinkExt;
use pretty_assertions::assert_eq;
use serde_json::json;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::Request;
use tokio_tungstenite::tungstenite::handshake::server::Response;

fn start(id: i64, call: &str) -> protocol::ClientRequest {
    serde_json::from_value(json!({"id":id,"method":"thread/realtime/start","params":{
        "threadId":"t","outputModality":"audio","version":"v3","transport":{"type":"existingCall","callId":call}
    }})).unwrap()
}

fn stop(id: i64) -> protocol::ClientRequest {
    serde_json::from_value(
        json!({"id":id,"method":"thread/realtime/stop","params":{"threadId":"t"}}),
    )
    .unwrap()
}

#[tokio::test]
async fn cloud_call_keeps_text_live_and_sends_only_call_scoped_requests() -> Result<()> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let native = cloud::Client::new(
        &HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
        &format!("http://{}", listener.local_addr()?),
        cloud::Credentials::new("token", "account")?,
    )?;
    let (attached, ready) = oneshot::channel();
    let (release, resume) = oneshot::channel();
    let (second_started, second_ready) = oneshot::channel();
    let (allow_close_ack, wait_for_stop) = oneshot::channel();
    let (cleaned, mut cleanup_seen) = mpsc::unbounded_channel();
    let (allow_cleanup, mut wait_for_cleanup) = mpsc::unbounded_channel();
    let peer = async {
        let mut socket = accept_signaling(&listener).await?;
        let start = read_message(&mut socket).await?;
        assert_eq!(start["method"], "thread/realtime/start");
        // The fake server clock is at the Unix epoch, independent of this machine.
        // A 30s admission window must use that clock, not expire on local wall time.
        let deadline = start["params"]["startBeforeUnixMs"].as_u64().unwrap();
        assert!((30_000..60_000).contains(&deadline), "deadline: {deadline}");
        assert_eq!(start["params"]["transport"]["callId"], "call");
        assert_eq!(start["params"]["realtimeSessionId"], "call");
        attached.send(()).unwrap();
        resume.await?;
        for message in [
            json!({"method":"turn/completed","params":{}}),
            json!({"method":"thread/realtime/transcript/delta","params":{"threadId":"other","role":"assistant","delta":"wrong"}}),
            json!({"id":1,"method":"item/tool/requestUserInput","params":{}}),
            json!({"id":100,"error":{"code":-32000,"message":"not this request"}}),
            json!({"method":"thread/realtime/transcript/delta","params":{"threadId":"t","role":"assistant","delta":"hello"}}),
            json!({"id":1,"result":{}}),
        ] {
            send_message(&mut socket, message).await?;
        }
        let denied = read_message(&mut socket).await?;
        let sensitive = json!({"code":-32001, "message":"fake-secret-message", "data":{"token":"fake-secret-data"}});
        send_message(&mut socket, json!({"id":denied["id"], "error":sensitive})).await?;
        assert_scoped_stop(&denied, "call");
        let stop = read_message(&mut socket).await?;
        assert_scoped_stop(&stop, "call");
        assert_ne!(stop["id"], denied["id"]);
        reply(&mut socket, &stop["id"]).await?;
        drop(socket);
        let mut socket = accept_signaling(&listener).await?;
        let start = read_message(&mut socket).await?;
        reply(&mut socket, &start["id"]).await?;
        for _ in 0..2 {
            let stop = read_message(&mut socket).await?;
            assert_scoped_stop(&stop, "denied");
            send_message(&mut socket, json!({"id":stop["id"], "error":sensitive})).await?;
        }
        // A second rejection ends this local call without a third request.
        assert!(!matches!(socket.next().await, Some(Ok(Message::Text(_)))));

        // Withhold the next start's reply. Stop must reach us promptly and must leave the
        // socket open until our scoped stop reply, even if start resolves in the meantime.
        let mut socket = accept_signaling(&listener).await?;
        let start = read_message(&mut socket).await?;
        assert_eq!(start["id"], 5);
        second_started.send(()).unwrap();
        let stop = read_message(&mut socket).await?;
        assert_scoped_stop(&stop, "next-call");
        reply(&mut socket, &start["id"]).await?;
        wait_for_stop.await?;
        send_message(&mut socket, json!({"id":stop["id"], "error":sensitive})).await?;
        let retry = read_message(&mut socket).await?;
        assert_scoped_stop(&retry, "next-call");
        assert_ne!(retry["id"], stop["id"]);
        reply(&mut socket, &retry["id"]).await?;
        for (call, confirm) in [("uncertain", true), ("unconfirmed", false)] {
            let mut socket = accept_signaling(&listener).await?;
            let start = read_message(&mut socket).await?;
            send_message(&mut socket, json!({"id":start["id"], "error":sensitive})).await?;
            let stop = read_message(&mut socket).await?;
            assert_scoped_stop(&stop, call);
            wait_for_cleanup.recv().await.expect("error delivered");
            if confirm {
                reply(&mut socket, &stop["id"]).await?;
            } else {
                send_message(&mut socket, json!({"id":stop["id"], "error":sensitive})).await?;
            }
            cleaned.send(()).unwrap();
            if !confirm {
                let retry = read_message(&mut socket).await?;
                assert_scoped_stop(&retry, call);
                reply(&mut socket, &retry["id"]).await?;
            }
        }
        Ok::<_, color_eyre::Report>(())
    };

    let (mut client, commands, output) = CloudClient::channel(/*capacity*/ 4);
    let mut replies = Replies::default();
    replies.install(
        "t",
        futures::stream::pending().boxed(),
        /*first_event*/ None,
        /*restored_turn_id*/ None,
        &output,
    );
    let mut requests = requests::Requests {
        client: Arc::new(native),
        account: serde_json::from_value(json!({"requiresOpenaiAuth": true}))?,
        user_config_files: vec![],
        loaded: None,
        warned_partial_history: None,
    };
    let worker = async {
        run_worker(commands, &mut requests, &mut replies, &output).await;
        Ok(())
    };
    let user = async {
        let handle = client.request_handle();
        let catalog = client
            .request(serde_json::from_value(json!({
                "id":0,"method":"thread/realtime/listVoices","params":{}
            }))?)
            .await?;
        assert_eq!(
            catalog,
            Ok(serde_json::to_value(
                protocol::ThreadRealtimeListVoicesResponse {
                    voices: codex_protocol::protocol::RealtimeVoicesList::builtin(),
                }
            )?)
        );
        let first_start = handle.request(start(/*id*/ 1, "call"));
        let navigation = async {
            ready.await?;
            // Reading the text connection cannot wait for the pending voice request.
            assert_eq!(
                client
                    .request(serde_json::from_value(
                        json!({"id":2,"method":"thread/loaded/list","params":{}})
                    )?)
                    .await?,
                Ok(json!({"data":["t"],"nextCursor":null}))
            );
            release.send(()).unwrap();
            Ok::<_, color_eyre::Report>(())
        };
        let (started, navigation) = tokio::join!(first_start, navigation);
        navigation?;
        assert_eq!(started?, Ok(json!({})));
        // Realtime notifications, including valid ones, come only from native Attach.
        assert!(client.next_event().now_or_never().is_none());
        let error = client.request(serde_json::from_value(json!({"id":3,"method":"thread/realtime/appendSpeech","params":{"threadId":"t","text":"speak"}}))?).await?.unwrap_err();
        assert_eq!(
            serde_json::to_value(error)?,
            json!({"code":-32601,"message":"thread/realtime/appendSpeech is not supported by the cloud backend yet."})
        );
        let rejected = json!({"code":-32001,"message":"Cloud rejected the voice request."});
        // One hangup must handle a rejection without a second user action.
        assert_eq!(client.request(stop(/*id*/ 40)).await?, Ok(json!({})));
        // This peer returns only a stop response; CCA can do that when already closed.
        assert_requested_close(client.next_event().await.expect("acknowledged stop"))?;
        // Repeating Stop after the socket is gone must not clear the TUI's pending final caption.
        assert_eq!(client.request(stop(/*id*/ 42)).await?, Ok(json!({})));
        assert!(client.next_event().now_or_never().is_none());

        assert_eq!(
            client.request(start(/*id*/ 43, "denied")).await?,
            Ok(json!({}))
        );
        assert_eq!(
            serde_json::to_value(client.request(stop(/*id*/ 44)).await?.unwrap_err())?,
            rejected
        );
        assert!(matches!(
            client.next_event().await,
            Some(AppServerEvent::ServerNotification(warning))
                if matches!(warning.as_ref(), protocol::ServerNotification::Warning(_))
        ));
        let Some(AppServerEvent::ServerNotification(close)) = client.next_event().await else {
            panic!("expected one local close");
        };
        assert_eq!(
            serde_json::to_value(close)?,
            json!({"method":"thread/realtime/closed","params":{"threadId":"t","reason":"transport_closed"}})
        );
        assert!(client.next_event().now_or_never().is_none());
        let second_start = handle.request(start(/*id*/ 5, "next-call"));
        let cancel = async {
            second_ready.await?;
            assert_eq!(client.request(stop(/*id*/ 6)).await?, Ok(json!({})));
            assert!(client.next_event().now_or_never().is_none());
            allow_close_ack.send(()).unwrap();
            Ok::<_, color_eyre::Report>(())
        };
        let (started, cancelled) = tokio::join!(second_start, cancel);
        cancelled?;
        assert!(started?.is_err());
        assert_requested_close(client.next_event().await.expect("cleanup acknowledgement"))?;
        assert!(client.next_event().now_or_never().is_none());
        for (call, confirm) in [("uncertain", true), ("unconfirmed", false)] {
            let error = client.request(start(/*id*/ 7, call)).await?.unwrap_err();
            assert_eq!(serde_json::to_value(error)?, rejected);
            assert!(client.next_event().now_or_never().is_none());
            allow_cleanup.send(()).unwrap();
            cleanup_seen.recv().await.expect("worker Stop attempted");
            if !confirm {
                let Some(AppServerEvent::ServerNotification(warning)) = client.next_event().await
                else {
                    panic!("expected warning");
                };
                assert_eq!(
                    serde_json::to_value(warning)?,
                    json!({"method":"warning","params":{"threadId":"t","message":"Your local voice call ended, but Cloud did not confirm that it disconnected."}})
                );
                assert_eq!(client.request(stop(/*id*/ 8)).await?, Ok(json!({})));
                assert_requested_close(client.next_event().await.expect("retry close"))?;
                assert!(client.next_event().now_or_never().is_none());
            }
        }
        client.shutdown().await?;
        Ok(())
    };
    tokio::try_join!(peer, worker, user)?;
    Ok(())
}

fn assert_scoped_stop(stop: &Value, call: &str) {
    assert_eq!(stop["method"], "thread/realtime/stop");
    let params = json!({"threadId":"t","realtimeSessionId":call});
    assert_eq!(stop["params"], params);
}

fn assert_requested_close(event: AppServerEvent) -> Result<()> {
    let AppServerEvent::ServerNotification(close) = event else {
        panic!("expected close");
    };
    assert_eq!(
        serde_json::to_value(close)?,
        json!({"method":"thread/realtime/closed","params":{"threadId":"t","reason":"requested"}})
    );
    Ok(())
}

type Socket = tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>;

async fn read_message(socket: &mut Socket) -> Result<Value> {
    let message = socket.next().await.expect("signaling request")?;
    Ok(serde_json::from_str(message.to_text()?)?)
}

async fn send_message(socket: &mut Socket, message: Value) -> Result<()> {
    socket.send(message.to_string().into()).await?;
    Ok(())
}

async fn reply(socket: &mut Socket, id: &Value) -> Result<()> {
    send_message(socket, json!({"id": id, "result": {}})).await
}

async fn accept_signaling(listener: &tokio::net::TcpListener) -> Result<Socket> {
    let (socket, _) = listener.accept().await?;
    let mut socket =
        tokio_tungstenite::accept_hdr_async(socket, |request: &Request, mut response: Response| {
            assert_eq!(request.uri().path(), "/");
            for (name, expected) in [
                ("authorization", "Bearer token"),
                (codex_http_client::CHATGPT_ACCOUNT_ID_HEADER, "account"),
                ("sec-websocket-protocol", "codex-app-server"),
            ] {
                assert_eq!(request.headers()[name].to_str().unwrap(), expected);
            }
            response
                .headers_mut()
                .insert("date", "Thu, 01 Jan 1970 00:00:00 GMT".parse().unwrap());
            response.headers_mut().insert(
                "sec-websocket-protocol",
                "codex-app-server".parse().unwrap(),
            );
            Ok(response)
        })
        .await?;
    // Initializing does not subscribe: do not let voice own approval requests.
    let initialize = read_message(&mut socket).await?;
    assert_eq!(initialize["method"], "initialize");
    send_message(&mut socket, json!({"method":"thread/name/updated","params":{"threadId":"other","threadName":"New title"}})).await?;
    reply(&mut socket, &initialize["id"]).await?;
    let initialized = read_message(&mut socket).await?;
    assert_eq!(initialized["method"], "initialized");
    Ok(socket)
}

#[tokio::test]
async fn queued_stop_closes_restart_before_the_socket_is_opened() -> Result<()> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let native = cloud::Client::new(
        &HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
        &format!("http://{}", listener.local_addr()?),
        cloud::Credentials::new("token", "account")?,
    )?;
    let closes = Arc::new(realtime_closes::Closes::default());
    let (output, mut events) = mpsc::unbounded_channel();
    let peer = async {
        let mut socket = accept_signaling(&listener).await?;
        let initial = read_message(&mut socket).await?;
        assert_eq!(initial["params"]["realtimeSessionId"], "previous");
        reply(&mut socket, &initial["id"]).await?;
        let cleanup = read_message(&mut socket).await?;
        assert_scoped_stop(&cleanup, "previous");
        assert_eq!(cleanup["id"], "cloud-voice-shutdown");
        reply(&mut socket, &cleanup["id"]).await?;
        // A Stop queued for the replacement must never reach the old socket.
        assert!(!matches!(socket.next().await, Some(Ok(Message::Text(_)))));
        Ok::<_, color_eyre::Report>(())
    };

    // The prior Start's caller has gone away, but a Stop queueing behind the
    // replacement Start must go to that replacement, not its cancelling predecessor.
    let (sender, commands) = mpsc::unbounded_channel();
    let (shutdown, stopping) = oneshot::channel();
    let queue = |request, admission| {
        let (response, received) = oneshot::channel();
        let command = realtime::Command::Request(Box::new(request), admission, response);
        sender.send(command).unwrap();
        received
    };
    let worker = realtime::run(
        Arc::new(native),
        /*login*/ None,
        commands,
        stopping,
        output,
        closes,
    );
    let ((), result, server) = tokio::join!(
        worker,
        async {
            assert_eq!(
                queue(start(/*id*/ 8, "previous"), Ok(())).await??,
                Ok(json!({}))
            );
            // Admission can fail even though a previous call's socket is still open.
            let rejected = queue(start(/*id*/ 9, "not-admitted"), Err(MissingReplyAttachment));
            assert_eq!(rejected.await??.unwrap_err().code, -32602);
            assert_eq!(queue(stop(/*id*/ 10), Ok(())).await??, Ok(json!({})));
            assert_requested_close(events.try_recv()?)?;

            let gone = queue(start(/*id*/ 0, "cancelling"), Ok(()));
            let started = queue(start(/*id*/ 1, "replacement"), Ok(()));
            let stopped = queue(stop(/*id*/ 2), Ok(()));
            drop(gone);
            assert_eq!(
                started.await??.unwrap_err().message,
                "Cloud voice startup was cancelled."
            );
            assert_eq!(stopped.await??, Ok(json!({})));
            assert_requested_close(events.try_recv()?)?;
            assert_requested_close(events.try_recv()?)?;
            assert!(events.try_recv().is_err());
            drop(shutdown);
            Ok(())
        },
        peer
    );
    server?;
    result
}

#[tokio::test]
async fn navigation_unloads_voice_without_dropping_a_parked_coding_turn() {
    for (visible, running) in [(false, false), (false, true), (true, false), (true, true)] {
        let turn = running.then(|| RunningTurn {
            turn_id: Some("turn".into()),
        });
        let (voice, mut commands) = mpsc::unbounded_channel();
        let (output, _events) = mpsc::unbounded_channel();
        let mut replies = Replies {
            voice: Some(voice),
            ..Default::default()
        };
        if visible {
            replies.visible.send_replace(["t".to_owned()].into());
        }
        replies.install(
            "t",
            futures::stream::pending().boxed(),
            /*first_event*/ None,
            /*restored_turn_id*/ None,
            &output,
        );
        // Reconnecting the same thread must not queue a stop for another thread.
        replies.install(
            "t",
            futures::stream::pending().boxed(),
            /*first_event*/ None,
            /*restored_turn_id*/ None,
            &output,
        );
        assert!(commands.try_recv().is_err());
        replies.active.as_mut().unwrap().turn = turn.clone();
        replies.install_replacement("next", (futures::stream::pending().boxed(), None), &output);
        assert!(matches!(commands.try_recv(), Ok(realtime::Command::Unload(id)) if id == "t"));
        assert!(commands.try_recv().is_err());
        assert_eq!(replies.active.as_ref().unwrap().thread_id, "next");
        assert_eq!(replies.parked.len(), usize::from(visible || running));
        if visible || running {
            assert!(replies.parked[0].attachment.turn == turn);
            replies.promote_parked("t", &output);
            assert!(
                matches!(commands.try_recv(), Ok(realtime::Command::Unload(id)) if id == "next")
            );
            assert!(commands.try_recv().is_err());
            assert!(replies.active.as_ref().unwrap().turn == turn);
            assert!(replies.parked.is_empty());
        }
    }
}
