#![cfg(test)]

//! Exercise Ollama startup through the real terminal handoff and embedded server.

use super::PtyCodex;
use super::STARTUP_TIMEOUT;
use super::write_test_config_with_bundled_models;
use anyhow::Result;
use anyhow::ensure;
use codex_state::SqliteConfig;
use std::process::Command;
use std::time::Instant;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::ResponseTemplate;
use wiremock::matchers::method;
use wiremock::matchers::path;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ollama_pull_waits_for_embedded_storage() -> Result<()> {
    for blocked in [true, false] {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "version": "0.20.0", "models": [], "data": []
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/pull"))
            .respond_with(ResponseTemplate::new(503))
            .expect(if blocked { 0 } else { 1 })
            .mount(&server)
            .await;

        let workspace = tempfile::tempdir()?;
        let home = tempfile::tempdir()?;
        write_test_config_with_bundled_models(home.path(), workspace.path())?;
        let sqlite = SqliteConfig::new_for_testing(home.path().try_into()?);
        if blocked {
            std::fs::create_dir(sqlite.state_db_path())?;
        }
        let binary = codex_utils_cargo_bin::cargo_bin("codex-tui")
            .or_else(|_| codex_utils_cargo_bin::cargo_bin("codex"))?;
        let mut command = Command::new(binary);
        command.env("CODEX_OSS_BASE_URL", format!("{}/v1", server.uri()));
        let mut terminal = PtyCodex::start_command(
            command,
            workspace.path(),
            home,
            &[
                "--no-daemon",
                "--oss",
                "--local-provider",
                "ollama",
                "-m",
                "fixture-model",
            ],
            /*editor*/ None,
        )?;
        let status = terminal.wait_for_exit(Instant::now() + STARTUP_TIMEOUT)?;
        ensure!(!status.success());
        let output = String::from_utf8_lossy(&terminal.output);
        if blocked {
            ensure!(output.contains("unable to open database file"), "{output}");
        } else {
            ensure!(output.contains("Pulling model fixture-model"), "{output}");
            ensure!(output.contains("failed to start pull"), "{output}");
        }
        server.verify().await;
    }
    Ok(())
}
