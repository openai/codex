//! Shared fixtures and request assertions for the plugin RPC tests.

use std::path::Path;
use std::time::Duration;

use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use app_test_support::ChatGptAuthFixture;
use app_test_support::write_chatgpt_auth;
use codex_config::types::AuthCredentialsStoreMode;
use codex_utils_absolute_path::AbsolutePathBuf;
use serde_json::json;
use tokio::time::sleep;
use tokio::time::timeout;
use wiremock::MockServer;

pub(super) fn write_plugins_enabled_config(codex_home: &Path) -> std::io::Result<()> {
    std::fs::write(
        codex_home.join("config.toml"),
        "[features]\nplugins = true\n",
    )
}

pub(super) fn write_remote_plugin_catalog_config(
    codex_home: &Path,
    base_url: &str,
) -> std::io::Result<()> {
    std::fs::write(
        codex_home.join("config.toml"),
        format!("chatgpt_base_url = \"{base_url}\"\n\n[features]\nplugins = true\n"),
    )
}

pub(super) fn write_chatgpt_test_auth(codex_home: &Path) -> Result<()> {
    write_chatgpt_auth(
        codex_home,
        ChatGptAuthFixture::new("chatgpt-token")
            .account_id("account-123")
            .chatgpt_user_id("user-123")
            .chatgpt_account_id("account-123"),
        AuthCredentialsStoreMode::File,
    )
}

pub(super) fn configure_remote_plugin_test(codex_home: &Path, server: &MockServer) -> Result<()> {
    write_remote_plugin_catalog_config(codex_home, &format!("{}/backend-api/", server.uri()))?;
    write_chatgpt_test_auth(codex_home)
}

pub(super) async fn wait_for_remote_plugin_request_count(
    server: &MockServer,
    method: &str,
    path_suffix: &str,
    expected_count: usize,
    wait: Duration,
) -> Result<()> {
    timeout(wait, async {
        loop {
            let requests = server
                .received_requests()
                .await
                .context("wiremock did not record requests")?;
            let count = requests
                .iter()
                .filter(|request| {
                    request.method == method && request.url.path().ends_with(path_suffix)
                })
                .count();
            ensure!(
                count <= expected_count,
                "expected exactly {expected_count} {method} {path_suffix} requests, got {count}"
            );
            if count == expected_count {
                return Ok(());
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await?
}

pub(super) fn write_installed_plugin(
    codex_home: &Path,
    marketplace_name: &str,
    plugin_name: &str,
) -> Result<()> {
    write_installed_plugin_with_version(codex_home, marketplace_name, plugin_name, "local")
}

pub(super) fn write_installed_plugin_with_version(
    codex_home: &Path,
    marketplace_name: &str,
    plugin_name: &str,
    plugin_version: &str,
) -> Result<()> {
    let plugin_root = codex_home
        .join("plugins/cache")
        .join(marketplace_name)
        .join(plugin_name)
        .join(plugin_version)
        .join(".codex-plugin");
    std::fs::create_dir_all(&plugin_root)?;
    std::fs::write(
        plugin_root.join("plugin.json"),
        format!(r#"{{"name":"{plugin_name}"}}"#),
    )?;
    Ok(())
}

pub(super) fn write_plugin_source(
    repo_root: &Path,
    plugin_name: &str,
    app_ids: &[&str],
) -> Result<()> {
    let plugin_root = repo_root.join(plugin_name);
    std::fs::create_dir_all(plugin_root.join(".codex-plugin"))?;
    std::fs::write(
        plugin_root.join(".codex-plugin/plugin.json"),
        format!(r#"{{"name":"{plugin_name}"}}"#),
    )?;

    let apps = app_ids
        .iter()
        .map(|app_id| ((*app_id).to_string(), json!({ "id": app_id })))
        .collect::<serde_json::Map<_, _>>();
    std::fs::write(
        plugin_root.join(".app.json"),
        serde_json::to_vec_pretty(&json!({ "apps": apps }))?,
    )?;
    Ok(())
}

pub(super) fn write_plugin_share_local_path_mapping(
    codex_home: &Path,
    remote_plugin_id: &str,
    plugin_path: &AbsolutePathBuf,
) -> Result<()> {
    let contents = serde_json::to_string_pretty(&json!({
        "localPluginPathsByRemotePluginId": { (remote_plugin_id): plugin_path },
    }))?;
    std::fs::create_dir_all(codex_home.join(".tmp"))?;
    std::fs::write(
        codex_home.join(".tmp/plugin-share-local-paths-v1.json"),
        format!("{contents}\n"),
    )?;
    Ok(())
}
