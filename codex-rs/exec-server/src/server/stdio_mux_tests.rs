//! Exercises CONNECT tunnels and the native session registry over one duplex stream.
#![cfg(test)]

use std::fmt::Write;
use std::time::Duration;

use super::*;
use crate::ExecServerRuntimeOptions;
use crate::connection::CHANNEL_CAPACITY;
use crate::rpc::SESSION_ALREADY_ATTACHED_ERROR_CODE;
use crate::server::transport::StdioMode;
use crate::server::transport::run_stdio;
use bytes::Bytes;
use codex_utils_path_uri::PathUri;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_util::task::AbortOnDropHandle;

struct Peer {
    client: h2::client::SendRequest<Bytes>,
    driver: AbortOnDropHandle<Result<(), h2::Error>>,
    worker: JoinHandle<Result<(), hyper::Error>>,
}

impl Peer {
    async fn start() -> Self {
        let runtime_paths = ExecServerRuntimeOptions::new(
            std::env::current_exe().unwrap(),
            /*codex_linux_sandbox_exe*/ None,
        )
        .unwrap();
        let processor = ConnectionProcessor::new(runtime_paths);
        let (server, peer) = tokio::io::duplex(/*max_buf_size*/ 8192);
        let (reader, writer) = tokio::io::split(server);
        let worker = tokio::spawn(run_stdio(reader, writer, StdioMode::Multiplexed, processor));
        let (client, driver) = h2::client::handshake(peer).await.unwrap();
        Self {
            client,
            worker,
            driver: AbortOnDropHandle::new(tokio::spawn(driver)),
        }
    }

    async fn open(&self) -> Tunnel {
        let request = Request::connect("rpc.local").body(()).unwrap();
        let (response, input) = self
            .client
            .clone()
            .ready()
            .await
            .unwrap()
            .send_request(request, /*end_of_stream*/ false)
            .unwrap();
        let response = response.await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        Tunnel {
            input,
            output: response.into_body(),
        }
    }

    async fn stop(self) {
        drop(self.driver);
        // Physical EOF (including abrupt disconnect) must release every handler.
        let _ = timeout(Duration::from_secs(5), self.worker)
            .await
            .expect("all handlers should finish promptly after physical EOF")
            .unwrap();
    }
}

struct Tunnel {
    input: h2::SendStream<Bytes>,
    output: h2::RecvStream,
}

impl Tunnel {
    fn send(&mut self, message: Value) {
        self.input
            .send_data(format!("{message}\n").into(), /*end_of_stream*/ false)
            .unwrap();
    }

    async fn response(&mut self) -> Value {
        let mut line = Vec::new();
        while !line.ends_with(b"\n") {
            let part = self.output.data().await.unwrap().unwrap();
            line.extend_from_slice(&part);
            self.output
                .flow_control()
                .release_capacity(part.len())
                .unwrap();
        }
        serde_json::from_slice(&line).unwrap()
    }

    async fn initialize(&mut self, resume_id: Option<&str>) -> Value {
        self.send(json!({
            "id": 1, "method": "initialize",
            "params": {"clientName": "test", "resumeSessionId": resume_id},
        }));
        let response = self.response().await;
        if response.get("result").is_some() {
            self.send(json!({"method": "initialized"}));
        }
        response
    }

    async fn session(&mut self) -> String {
        self.initialize(/*resume_id*/ None).await["result"]["sessionId"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    async fn detach(mut self) {
        self.input
            .send_data(Bytes::new(), /*end_of_stream*/ true)
            .unwrap();
        while let Some(part) = self.output.data().await {
            assert!(part.unwrap().is_empty());
        }
    }
}

#[tokio::test(start_paused = true)]
async fn response_eof_allows_immediate_resume_among_concurrent_sessions_then_expiry() {
    let peer = Peer::start().await;
    peer.open().await.detach().await; // readiness probe
    let mut a = peer.open().await;
    let mut b = peer.open().await;
    let id = a.session().await;
    let attached = b.initialize(Some(&id)).await;
    assert_eq!(
        attached["error"]["code"],
        SESSION_ALREADY_ATTACHED_ERROR_CODE
    );
    assert_ne!(b.session().await, id);
    a.detach().await;
    let mut a = peer.open().await;
    let resumed = a.initialize(Some(&id)).await;
    assert_eq!(resumed["result"]["sessionId"], id);
    a.detach().await;
    tokio::time::advance(Duration::from_secs(1)).await;
    let mut a = peer.open().await;
    let expired = a.initialize(Some(&id)).await;
    assert_eq!(
        expired["error"]["message"],
        format!("unknown session id {id}")
    );
    assert_ne!(a.session().await, id);
    peer.stop().await;
}

#[tokio::test]
async fn reset_allows_resume_and_keeps_an_initialized_sibling_usable() {
    let peer = Peer::start().await;
    let mut a = peer.open().await;
    let mut b = peer.open().await;
    let id = a.session().await;
    b.session().await;
    a.input.send_reset(h2::Reason::CANCEL);

    let mut replacement = peer.open().await;
    // RST_STREAM has no detach acknowledgement. Retry while the old handler is attached.
    let resumed = timeout(Duration::from_secs(5), async {
        loop {
            let response = replacement.initialize(Some(&id)).await;
            if response["error"]["code"] != SESSION_ALREADY_ATTACHED_ERROR_CODE {
                break response;
            }
        }
    })
    .await
    .expect("reset should release the session");
    assert_eq!(resumed["result"]["sessionId"], id);
    b.send(json!({"id": 2, "method": "environment/status"}));
    assert_eq!(
        b.response().await,
        json!({"id": 2, "result": {"status": "ready"}})
    );
    peer.stop().await;
}

#[tokio::test]
async fn physical_eof_interrupts_pending_read_with_full_input_queue() {
    let peer = Peer::start().await;
    let mut tunnel = peer.open().await;
    tunnel.session().await;
    let argv = if cfg!(windows) {
        vec!["cmd.exe", "/D", "/C", "set /p line="]
    } else {
        vec!["/bin/sh", "-c", "IFS= read -r line"]
    };
    tunnel.send(json!({
        "id": 2, "method": "process/start",
        "params": {
            "processId": "blocked", "argv": argv, "tty": false, "pipeStdin": true,
            "env": {"PATH": std::env::var("PATH").unwrap_or_default()},
            "cwd": PathUri::from_host_native_path(std::env::current_dir().unwrap()).unwrap(),
        },
    }));
    assert_eq!(tunnel.response().await["result"]["processId"], "blocked");

    // The status reply acknowledges the DATA frame containing the long read and its backlog.
    let status = json!({"id": 3, "method": "environment/status"});
    let read = json!({
        "id": 4, "method": "process/read", "params": {"processId": "blocked", "waitMs": 60_000},
    });
    let mut batch = format!("{status}\n{read}\n");
    for offset in 0..=CHANNEL_CAPACITY {
        let request = json!({"id": 5 + offset, "method": "environment/status"});
        writeln!(batch, "{request}").unwrap();
    }
    tunnel
        .input
        .send_data(batch.into(), /*end_of_stream*/ false)
        .unwrap();
    assert_eq!(
        tunnel.response().await,
        json!({"id": 3, "result": {"status": "ready"}})
    );
    peer.stop().await;
}
