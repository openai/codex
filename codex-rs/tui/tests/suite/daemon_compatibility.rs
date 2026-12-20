//! Exercises daemon compatibility recovery through real TUI startup.

use super::focus_palette::PtyCodex;
use super::focus_palette::prepare_timed_startup;
use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use anyhow::ensure;
use codex_app_server_protocol::InitializeResponse;
use codex_app_server_protocol::JSONRPCMessage;
use futures::SinkExt;
use futures::StreamExt;
use serde_json::json;
use tokio::net::UnixListener;
use tokio::net::UnixStream;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;

async fn read_version_probe_message(
    probe: &mut WebSocketStream<UnixStream>,
) -> Result<JSONRPCMessage> {
    let frame = probe
        .next()
        .await
        .context("daemon version probe disconnected")??;
    Ok(serde_json::from_str(frame.to_text()?)?)
}

enum FeatureOverride {
    Enable,
    Disable,
    None,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn incompatible_daemon_can_run_embedded_for_explicitly_enabled_feature() -> Result<()> {
    FeatureOverride::Enable.check_embedded_fallback().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn incompatible_daemon_can_run_embedded_for_explicitly_disabled_feature() -> Result<()> {
    FeatureOverride::Disable.check_embedded_fallback().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_handshake_after_compatibility_check_falls_back_to_embedded() -> Result<()> {
    FeatureOverride::None.check_embedded_fallback().await
}

impl FeatureOverride {
    async fn check_embedded_fallback(self) -> Result<()> {
        let enabled = matches!(self, Self::Enable);
        let fail_handshake = matches!(self, Self::None);
        // The startup screen displays the cwd, so a checkout named "warning" can match early.
        let workspace = tempfile::tempdir_in("/tmp")?;
        let cwd = workspace.path().canonicalize()?;
        let home = tempfile::tempdir_in("/tmp")?;
        // A running daemon has already migrated its databases.
        prepare_timed_startup(home.path(), &cwd).await?;
        let config_path = home.path().join("config.toml");
        let config = std::fs::read_to_string(&config_path)?;
        std::fs::write(
            config_path,
            format!("tui.status_line = ['thread-id', 'run-state']\n{config}"),
        )?;
        let socket = codex_app_server_client::app_server_control_socket_path(home.path())?;
        std::fs::create_dir_all(
            socket
                .parent()
                .context("missing control socket directory")?,
        )?;
        let listener = UnixListener::bind(socket.as_path())?;
        let initialize = InitializeResponse {
            user_agent: "daemon-test/0.0.0".into(),
            codex_home: home.path().try_into()?,
            platform_family: std::env::consts::FAMILY.into(),
            platform_os: std::env::consts::OS.into(),
        };
        let server = tokio::spawn(async move {
            let mut socket = loop {
                let (stream, _) = listener.accept().await?;
                if let Ok(socket) = tokio_tungstenite::accept_async(stream).await {
                    break socket;
                }
            };
            while let Some(Ok(Message::Text(text))) = socket.next().await {
                let JSONRPCMessage::Request(request) = serde_json::from_str(&text)? else {
                    continue;
                };
                let response = match request.method.as_str() {
                    "initialize" => {
                        json!({"id": request.id, "result": initialize})
                    }
                    "config/read" => {
                        json!({"id": request.id, "result": {"config": {}, "layers": []}})
                    }
                    "configRequirements/read" => {
                        json!({"id": request.id, "result": {"requirements": null}})
                    }
                    "experimentalFeature/list" => json!({"id": request.id, "result": {"data": [{
                        "name": "api_key_model_discovery", "stage": "stable",
                        "displayName": null, "description": null, "announcement": null,
                        "enabled": !enabled, "defaultEnabled": true,
                    }], "nextCursor": null}}),
                    _ => panic!("unexpected request: {}", request.method),
                };
                socket
                    .send(Message::Text(response.to_string().into()))
                    .await?;
            }
            if fail_handshake {
                // The compatibility check succeeded. Reject the actual session handshake.
                let (mut stream, _) = listener.accept().await?;
                tokio::io::AsyncWriteExt::write_all(
                    &mut stream,
                    b"HTTP/1.1 503 Service Unavailable\r\n\r\n",
                )
                .await?;
                return Ok(listener.into_std()?);
            }
            // Recovery checks the daemon version on a new connection before offering a choice.
            let (stream, _) = listener.accept().await?;
            let mut probe = tokio_tungstenite::accept_async(stream).await?;
            let JSONRPCMessage::Request(request) = read_version_probe_message(&mut probe).await?
            else {
                bail!("expected initialize request from the daemon version probe");
            };
            ensure!(
                request.method == "initialize"
                    && request.params.as_ref().is_some_and(
                        |params| params["clientInfo"]["name"] == "codex_app_server_daemon"
                    ),
                "expected the daemon version probe after the compatibility check",
            );
            let response = json!({"id": request.id, "result": initialize});
            probe
                .send(Message::Text(response.to_string().into()))
                .await?;
            let initialized = read_version_probe_message(&mut probe).await?;
            ensure!(
                matches!(initialized, JSONRPCMessage::Notification(n) if n.method == "initialized"),
                "daemon version probe did not acknowledge initialize",
            );
            Ok::<_, anyhow::Error>(listener.into_std()?)
        });
        if fail_handshake {
            let mut terminal = PtyCodex::start(&cwd, home, &[])?;
            terminal.wait_for_startup()?;
            terminal.wait_for_screen(" · Ready")?;
            tokio::time::timeout(std::time::Duration::from_secs(/*secs*/ 5), server).await???;
            return Ok(());
        }
        let feature = format!("features.api_key_model_discovery={enabled}");
        let mut terminal = PtyCodex::start(&cwd, home, &["-c", &feature])?;
        terminal.wait_for_screen("Background server has incompatible feature settings")?;
        let listener = tokio::time::timeout(std::time::Duration::from_secs(/*secs*/ 5), server)
            .await
            .context("recovery prompt appeared without a completed daemon version probe")???;
        terminal.write_input(b"1")?;
        terminal.wait_for_startup()?;
        terminal.wait_for_screen("warning")?;
        terminal.write_input(b"\x14")?;
        let (snapshot, warning_end) = match self {
            Self::None => unreachable!(),
            Self::Enable => (
                "daemon_feature_mismatch",
                "api_key_model_discovery to be enabled.",
            ),
            Self::Disable => (
                "daemon_override_mismatch",
                "api_key_model_discovery to be disabled.",
            ),
        };
        terminal.wait_for_screen(warning_end)?;
        let screen = terminal.screen_contents();
        let warning = screen
            .lines()
            .find(|line| line.contains("Running without the shared background server"))
            .context("missing warning line")?;
        insta::assert_snapshot!(snapshot, warning);
        terminal.write_input(b"\x14")?;
        // Attaching the initial thread dismisses any open status panel. The status
        // line shows the separator only once the thread ID is present.
        terminal.wait_for_screen(" · Ready")?;
        // Submit the command as one paste event, not a partially buffered key burst.
        terminal.write_input(b"\x1b[200~/status\x1b[201~")?;
        terminal.wait_for_screen("/status")?;
        terminal.write_input(b"\r")?;
        terminal.wait_for_screen("Model:")?;
        ensure!(!terminal.screen_contains("unix://"));
        // No one has accepted since the probe. Even a retry that immediately disconnected
        // and fell back to embedded would still be queued on this nonblocking listener.
        match listener.accept() {
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(err) => return Err(err.into()),
            Ok(_) => {
                bail!("TUI reconnected to the daemon after choosing to run without it ({feature})")
            }
        }
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approval_preset_is_scoped_to_the_initial_thread() -> Result<()> {
    let workspace = tempfile::tempdir()?;
    let cwd = workspace.path().canonicalize()?;
    for (args, shared) in [
        (&["--approve-for-me"][..], true),
        (
            &[
                "-s",
                "read-only",
                "-a",
                "never",
                "fork",
                "--last",
                "--all",
                "--not-so-yolo",
            ][..],
            true,
        ),
        (
            &["--approve-for-me", "-c", "approval_policy='never'"][..],
            false,
        ),
    ] {
        let home = tempfile::tempdir_in("/tmp")?;
        super::focus_palette::write_test_config_with_bundled_models(home.path(), &cwd)?;
        let path = home.path().join("config.toml");
        let config = std::fs::read_to_string(&path)?;
        std::fs::write(
            path,
            format!(
                "sandbox_mode = 'read-only'\napproval_policy = 'never'\ntui.status_line = ['permissions', 'approval-mode', 'thread-id']\n{config}\n[projects.'/']\ntrust_level = 'trusted'\n"
            ),
        )?;
        app_test_support::create_fake_rollout(
            home.path(),
            "2025-01-02T10-00-00",
            "2025-01-02T10:00:00Z",
            "Fork source",
            Some("openai"),
            /*git_info*/ None,
        )?;
        let (mut daemon, _) = super::unix_daemon::start(home.path(), &[]).await?;
        let mut terminal = PtyCodex::start_cli(&cwd, home, args)?;
        // The trailing separator appears once the initial thread is attached.
        terminal.wait_for_screen("Approve for me ·")?;
        terminal.write_input(b"\x1b[200~/status\x1b[201~\r")?;
        terminal.wait_for_screen("Session status")?;
        // A PTY read can end mid-row. Wait for the row after Server or Permissions.
        terminal.wait_for_screen("Model:")?;
        let status = terminal.screen_contents();
        ensure!(
            status.contains("Local background server") == shared,
            "{args:?}: {status}"
        );
        // Ctrl+L moves one tab without an Escape prefix that could dismiss the panel.
        terminal.write_input(b"\x0c")?;
        terminal.wait_for_screen("Agents.md:")?;
        let status = terminal.screen_contents();
        // Managed network access and additional writable roots can change the label.
        ensure!(
            status
                .lines()
                .any(|line| line.contains("Permissions:")
                    && line.to_lowercase().contains("workspace")),
            "{args:?}: {status}"
        );
        terminal.write_input(b"\x1b")?;
        terminal.wait_for_screen("· Approve for me")?;
        terminal.write_input(b"\x1b[200~/new\x1b[201~\r")?;
        terminal.wait_for_screen("Read Only · never")?;
        drop(terminal);
        daemon.kill().await?;
    }
    Ok(())
}
