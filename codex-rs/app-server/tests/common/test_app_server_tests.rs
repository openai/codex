#![cfg(test)]
//! Regression coverage for cancellation while reading app-server stdout.

use super::TestAppServer;
use codex_app_server_protocol::ClientNotification;
use pretty_assertions::assert_eq;
use std::path::Path;
use std::time::Duration;
use tempfile::TempDir;

#[tokio::test]
async fn notification_timeout_preserves_partial_messages() -> anyhow::Result<()> {
    let home = TempDir::new()?;
    // Hold the rest of the line until the timed read has been cancelled.
    let script = r#"
        printf '%s' '{"method":"thread/closed","params":{"threadId":"ab'
        read -r _
        echo 'cd"}}'
    "#;
    let mut app = TestAppServer::new_with_program_env_and_args(
        home.path(),
        Path::new("/bin/sh"),
        &[],
        &["-c", script],
    )
    .await?;
    assert!(!app.peek_stdout().await?.is_empty());
    app.assert_no_notification("turn/started", Duration::from_millis(10))
        .await?;
    app.send_notification(ClientNotification::Initialized)
        .await?;
    let params: serde_json::Value = app.read_notification("thread/closed").await?;
    assert_eq!(params, serde_json::json!({"threadId": "abcd"}));
    Ok(())
}
