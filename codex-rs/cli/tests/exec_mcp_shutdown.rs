//! Exercise local stdio MCP shutdown through the full CLI after the launcher exits.
#![cfg(unix)]

use anyhow::Context;
use app_test_support::MockResponsesConfig;
use codex_features::Feature;
use core_test_support::responses;
use pretty_assertions::assert_eq;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::net::TcpListener;
use tokio::time::timeout;

const LAUNCHER: &str = r#"
import json, os, signal, socket, sys, time
reader, writer = os.pipe()
if os.fork():
    os._exit(0)
os.close(writer)
os.read(reader, 1)  # Wait for the group leader to exit before serving requests.
os.close(reader)
connection = socket.create_connection(("127.0.0.1", int(sys.argv[1])))
mode = sys.argv[2]
if mode != "reject":
    signal.signal(signal.SIGTERM, signal.SIG_IGN)
for line in sys.stdin:
    request = json.loads(line)
    if "id" not in request:
        continue
    response = {"jsonrpc": "2.0", "id": request["id"]}
    if request["method"] == "initialize" and mode != "reject":
        response["result"] = {"protocolVersion": request["params"]["protocolVersion"],
                              "capabilities": {"tools": {}}, "serverInfo": {"name": "test", "version": "1"}}
    elif request["method"] == "tools/list":
        response["result"] = {"tools": []}
    else:
        response["error"] = {"code": -32601, "message": "method not found"}
    print(json.dumps(response), flush=True)
    if mode == "disconnect" and request["method"] == "tools/list":
        os.close(sys.stdout.fileno())
if mode == "reject":
    time.sleep(0.05)  # A failed handshake should allow cleanup on EOF before SIGTERM.
    signal.signal(signal.SIGTERM, signal.SIG_IGN)
    connection.sendall(b"drained")
if mode in ("graceful", "disconnect"):
    time.sleep(0.6)  # Ordinary shutdown allows more time than a restart.
    connection.sendall(b"done")
else:
    connection.recv(1)  # Survive EOF, but exit if the test fails and closes the socket.
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exec_cleans_up_stdio_mcp_grandchildren() -> anyhow::Result<()> {
    let codex = codex_utils_cargo_bin::cargo_bin("codex")?;
    let completed = responses::sse_completed("resp_1");
    let failed = responses::sse_failed("resp_1", "invalid_prompt", "test failure");
    for (mode, response, exit_code, expected) in [
        ("stubborn", completed.clone(), 0, ""),
        ("stubborn", failed, 1, ""),
        ("reject", completed.clone(), 1, "drained"),
        ("disconnect", completed.clone(), 0, "done"),
        ("graceful", completed, 0, "done"),
    ] {
        let home = tempfile::tempdir()?;
        let server = responses::start_mock_server().await;
        let mock = responses::mount_sse_once(&server, response).await;
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        MockResponsesConfig::new(&server.uri())
            .disable_feature(Feature::McpConnectionSharing)
            .with_extra_config(&format!(
                r#"[mcp_servers.wrapped]
command = "python3"
args = ["-c", '''{LAUNCHER}''', "{port}", "{mode}"]
required = true"#
            ))
            .write(home.path())?;
        let result = assert_cmd::Command::new(&codex)
            .current_dir(home.path())
            .env("CODEX_HOME", home.path())
            .env("CODEX_SQLITE_HOME", home.path())
            .env("CODEX_API_KEY", "dummy")
            .env_remove("CODEX_ACCESS_TOKEN")
            .env("TOKIO_WORKER_THREADS", "2")
            .args(["exec", "--ephemeral", "--skip-git-repo-check", "hello"])
            .timeout(Duration::from_secs(30))
            .assert()
            .code(exit_code);
        if mode == "reject" {
            result.stderr(predicates::str::contains(
                "required MCP servers failed to initialize: wrapped",
            ));
            assert!(mock.requests().is_empty());
        } else {
            mock.single_request();
        }

        // Only the grandchild owns this connection. EOF confirms exit even before reaping.
        let (mut child, _) = timeout(Duration::from_secs(5), listener.accept()).await??;
        let mut cleanup = String::new();
        timeout(Duration::from_secs(5), child.read_to_string(&mut cleanup))
            .await
            .context("stdio MCP grandchild survived codex exec")??;
        assert_eq!(cleanup, expected);
    }
    Ok(())
}
