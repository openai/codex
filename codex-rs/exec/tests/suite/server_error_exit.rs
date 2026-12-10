#![cfg(not(target_os = "windows"))]
#![allow(clippy::unwrap_used)]

use core_test_support::responses;
use core_test_support::test_codex_exec::test_codex_exec;
#[cfg(unix)]
use pretty_assertions::assert_eq;
#[cfg(unix)]
use std::process::Stdio;
#[cfg(unix)]
use tokio::io::AsyncReadExt;

#[cfg(unix)]
#[tokio::test]
async fn sigterm_stops_the_command_and_child_with_blocked_json_stdout() -> anyhow::Result<()> {
    check_sigterm_cleanup(BlockedPipe::JsonStdout).await
}

#[cfg(unix)]
#[tokio::test]
async fn sigterm_stops_the_command_and_child_with_blocked_human_stderr() -> anyhow::Result<()> {
    check_sigterm_cleanup(BlockedPipe::HumanStderr).await
}

#[cfg(unix)]
enum BlockedPipe {
    JsonStdout,
    HumanStderr,
}

#[cfg(unix)]
impl BlockedPipe {
    fn command(
        &self,
        test: &core_test_support::test_codex_exec::TestCodexExecBuilder,
        server: &wiremock::MockServer,
        writer: Stdio,
    ) -> tokio::process::Command {
        let cmd = test.cmd_with_server(server);
        let mut cli = tokio::process::Command::new(cmd.get_program());
        cli.args(cmd.get_args())
            .envs(cmd.get_envs().filter_map(|(k, v)| v.map(|v| (k, v))))
            // Only the event processor should fill the pipe.
            .env("RUST_LOG", "off")
            .current_dir(test.cwd_path())
            .arg("--skip-git-repo-check")
            .stdin(Stdio::null())
            .kill_on_drop(true);
        match self {
            Self::JsonStdout => cli.arg("--json").stdout(writer),
            Self::HumanStderr => cli.stderr(writer).stdout(Stdio::null()),
        };
        cli
    }
}

#[cfg(unix)]
#[tokio::test]
async fn nonblocking_output_delivers_the_whole_message_once() -> anyhow::Result<()> {
    core_test_support::skip_if_no_network!(Ok(()));

    // One line exceeds the pipe capacity, so the writer must resume partway through it.
    let message = "0123456789abcdef".repeat(32 * 1024);
    for pipe in [BlockedPipe::JsonStdout, BlockedPipe::HumanStderr] {
        let test = test_codex_exec();
        let server = responses::start_mock_server().await;
        responses::mount_sse_once(
            &server,
            responses::sse(vec![
                responses::ev_response_created("r"),
                responses::ev_assistant_message("m", &message),
                responses::ev_completed("r"),
            ]),
        )
        .await;
        let (sender, mut reader) = tokio::net::unix::pipe::pipe()?;
        let writer = Stdio::from(sender.into_nonblocking_fd()?);
        let mut child = pipe.command(&test, &server, writer).arg("reply").spawn()?;
        let mut output = String::new();
        reader.read_to_string(&mut output).await?;
        assert!(child.wait().await?.success());
        match pipe {
            BlockedPipe::JsonStdout => {
                let events = output
                    .lines()
                    .map(serde_json::from_str::<serde_json::Value>)
                    .collect::<Result<Vec<_>, _>>()?;
                let messages = events
                    .iter()
                    .filter_map(|event| event["item"]["text"].as_str());
                assert_eq!(messages.collect::<Vec<_>>(), [message.as_str()]);
            }
            BlockedPipe::HumanStderr => {
                assert_eq!(output.lines().filter(|line| *line == message).count(), 1);
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
async fn check_sigterm_cleanup(pipe: BlockedPipe) -> anyhow::Result<()> {
    use std::process::Command;
    use tokio::time::timeout_at;

    core_test_support::skip_if_no_network!(Ok(()));
    core_test_support::skip_if_sandbox!(Ok(()));
    let test = test_codex_exec();
    let server = responses::start_mock_server().await;
    let fifo = test.cwd_path().join("ready");
    assert!(Command::new("mkfifo").arg(&fifo).status()?.success());
    let mut ready = tokio::net::unix::pipe::OpenOptions::new().open_receiver(&fifo)?;
    // The command appears in both the JSON start event and the human log.
    // Keep it larger than a typical pipe but below Linux's 128 KiB argument limit.
    // The FIFO byte signals that sleep has started. EOF requires both processes to exit.
    let padding = "x".repeat(112 * 1024);
    let args = serde_json::json!({
        "cmd": format!("exec > ready; sleep 60 & printf .; wait # {padding}"),
        "shell": "/bin/sh",
        "login": false,
        "yield_time_ms": 60_000,
    });
    responses::mount_sse_once(
        &server,
        responses::sse(vec![
            responses::ev_function_call("wait", "exec_command", &args.to_string()),
            responses::ev_completed("r1"),
        ]),
    )
    .await;

    let mut cli = pipe.command(&test, &server, Stdio::piped());
    #[cfg(target_os = "macos")]
    cli.args(["--sandbox", "workspace-write"]);
    #[cfg(not(target_os = "macos"))]
    cli.arg("--dangerously-bypass-approvals-and-sandbox");
    let mut cli = cli.arg("wait").spawn()?;
    tokio::select! {
        byte = ready.read_u8() => byte?,
        status = cli.wait() => anyhow::bail!("exec exited before the command started: {status:?}"),
    };
    // Read into the large event, then hold the pipe open without draining it.
    let reader: &mut (dyn tokio::io::AsyncRead + Unpin) = match pipe {
        BlockedPipe::JsonStdout => cli.stdout.as_mut().expect("stdout is piped"),
        BlockedPipe::HumanStderr => cli.stderr.as_mut().expect("stderr is piped"),
    };
    reader.read_exact(&mut [0; 8192]).await?;
    let pid = cli.id().expect("exec is running").to_string();
    assert!(
        Command::new("kill")
            .args(["-TERM", &pid])
            .status()?
            .success()
    );
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    assert_eq!(timeout_at(deadline, cli.wait()).await??.code(), Some(1));
    assert_eq!(timeout_at(deadline, ready.read(&mut [0])).await??, 0);
    Ok(())
}

/// Verify that when the server reports an error, `codex-exec` exits with a
/// non-zero status code so automation can detect failures.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exits_non_zero_when_server_reports_error() -> anyhow::Result<()> {
    let test = test_codex_exec();

    // Mock a simple Responses API SSE stream that immediately reports a
    // `response.failed` event with an error message.
    let server = responses::start_mock_server().await;
    let body = responses::sse(vec![serde_json::json!({
        "type": "response.failed",
        "response": {
            "id": "resp_err_1",
            "error": {"code": "rate_limit_exceeded", "message": "synthetic server error"}
        }
    })]);
    responses::mount_sse_once(&server, body).await;

    test.cmd_with_server(&server)
        .arg("--skip-git-repo-check")
        .arg("tell me something")
        .arg("--experimental-json")
        .assert()
        .code(1);

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gateway_spend_limit_sanitizes_only_human_output() -> anyhow::Result<()> {
    use pretty_assertions::assert_eq;
    use serde_json::json;

    let server = responses::start_mock_server().await;
    let message = concat!(
        "\x1b[31mAsk\x1b[0m \x1b]8;id=help;https://example.com/hidden\x1b\\admin\x1b]8;;\x1b\\",
        "\r\nVisit https://example.com/access?team=a&limit=50#request\x07",
    );
    let response = wiremock::ResponseTemplate::new(429).set_body_json(json!({"error": {
        "type": "usage_limit_reached",
        "code": "spend_limit_reached",
        "message": message,
    }}));
    responses::mount_response_sequence(&server, vec![response; 2]).await;

    let test = test_codex_exec();
    let run = |args: &[&str]| {
        test.cmd_with_server(&server)
            .arg("--skip-git-repo-check")
            .args(args)
            .arg("hello")
            .assert()
            .code(1)
    };
    let human = run(&["--color", "never"]);
    let stderr = std::str::from_utf8(&human.get_output().stderr)?;
    assert!(
        stderr
            .contains("ERROR: Ask admin\nVisit https://example.com/access?team=a&limit=50#request"),
        "{stderr:?}"
    );
    assert!(!stderr.contains(['\x1b', '\r', '\x07']), "{stderr:?}");

    let json_output = run(&["--json"]);
    let stdout = std::str::from_utf8(&json_output.get_output().stdout)?;
    let terminal: serde_json::Value = serde_json::from_str(stdout.lines().last().unwrap())?;
    assert_eq!(
        terminal,
        json!({"type": "turn.failed", "error": {"message": message}})
    );
    Ok(())
}
