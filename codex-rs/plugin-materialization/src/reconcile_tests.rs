#![cfg(test)]
//! Exercise pagination, cache ownership and partial failures with a real cache directory.

use super::*;
use crate::remote::REMOTE_GLOBAL_MARKETPLACE_NAME;
use codex_core_plugin_common::installed::REMOTE_PLUGIN_INSTALL_METADATA_FILE;
use codex_http_client::HttpClientFactory;
use codex_http_client::OutboundProxyPolicy;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::ResponseTemplate;
use wiremock::matchers::method;
use wiremock::matchers::path;
use wiremock::matchers::query_param;
use wiremock::matchers::query_param_is_missing;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

#[cfg(debug_assertions)]
#[tokio::test]
async fn distinct_plugins_download_concurrently() -> TestResult {
    if std::env::var(ALLOW_HTTP).as_deref() != Ok("1") {
        return run_with_download_limit("distinct_plugins_download_concurrently", Some("8"));
    }

    let home = tempfile::tempdir()?;
    let server = MockServer::start().await;
    let rows = ["linear", "slack", "github", "notion", "calendar"].map(|name| {
        let mut row = plugin(name);
        row["release"]["bundle_size_bytes"] = json!(4 * 1024 * 1024);
        row["release"]["bundle_download_url"] = json!(format!("{}/bundle/{name}", server.uri()));
        row
    });
    serve_inventory(&server, &rows).await;
    let downloads = Mock::given(wiremock::matchers::path_regex("^/bundle/"))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(60)))
        .expect(4)
        .mount_as_scoped(&server)
        .await;

    tokio::select! {
        _ = prepare(&home, &server, BundleSelection::All(None)) => panic!("downloads should still be pending"),
        result = tokio::time::timeout(Duration::from_secs(5), downloads.wait_until_satisfied()) => result?,
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn downloads_stay_serial_after_retry() -> TestResult {
    if std::env::var(ALLOW_HTTP).as_deref() != Ok("1") {
        run_with_loopback_http("downloads_stay_serial_after_retry")?;
        return run_with_download_limit("downloads_stay_serial_after_retry", Some("2"));
    }
    let home = tempfile::tempdir()?;
    let server = MockServer::start().await;
    let rows = ["linear", "slack", "github", "notion"].map(|name| {
        let mut row = plugin(name);
        row["release"]["bundle_size_bytes"] = json!(1);
        row["release"]["bundle_download_url"] = json!(format!("{}/bundle/{name}", server.uri()));
        row
    });
    serve_inventory(&server, &rows).await;
    // Another parallel batch would hit the one-byte limit and retry GitHub and Notion.
    let parallel = std::env::var_os("CODEX_MAX_PARALLEL_PLUGIN_DOWNLOADS").is_some();
    let linear_attempts = if parallel { 2 } else { 1 };
    for (name, attempts) in [("linear", linear_attempts), ("github", 1), ("notion", 1)] {
        Mock::given(path(format!("/bundle/{name}")))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_bytes(plugin_bundle(name, /*with_hooks*/ false)?),
            )
            .expect(attempts)
            .mount(&server)
            .await;
    }
    Mock::given(path("/bundle/slack"))
        .respond_with(ResponseTemplate::new(403))
        .expect(1)
        .mount(&server)
        .await;
    let plan = prepare(&home, &server, BundleSelection::All(None)).await?;
    let changes = plan.commit(|_| false).await?;
    assert_eq!(
        changes
            .materialized_plugins
            .into_iter()
            .collect::<HashSet<_>>(),
        HashSet::from([id("linear"), id("github"), id("notion")])
    );
    assert_eq!(
        changes.failed_ids,
        BTreeSet::from(["plugins~slack".to_owned()])
    );
    Ok(())
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn solo_retries_preserve_concurrent_install_hints() -> TestResult {
    if std::env::var(ALLOW_HTTP).as_deref() != Ok("1") {
        return run_with_download_limit(
            "solo_retries_preserve_concurrent_install_hints",
            Some("2"),
        );
    }

    let home = tempfile::tempdir()?;
    let server = MockServer::start().await;
    let mut rows = Vec::new();
    for name in ["linear", "slack"] {
        let store = PluginStore::try_new(home.path().to_owned())?;
        let mut row = plugin(name);
        row["release"]["bundle_size_bytes"] = json!(1);
        row["release"]["bundle_download_url"] = json!(format!("{}/bundle/{name}", server.uri()));
        rows.push(row);
        Mock::given(path(format!("/bundle/{name}")))
            .respond_with(move |_: &wiremock::Request| {
                let root = store.plugin_root(&id(name), "1.0.0");
                if !root.as_path().exists() {
                    cache_remote(&store, name).unwrap();
                    write_manifest(root.as_path(), name).unwrap();
                    fs::write(root.join(".mcp.json").as_path(), MCP_CONFIG).unwrap();
                }
                let bytes = crate::plugin_bundle_archive::pack_plugin_bundle_tar_gz(
                    root.as_path(),
                    /*max_bytes*/ 4096,
                )
                .unwrap();
                ResponseTemplate::new(200).set_body_bytes(bytes)
            })
            .expect(2)
            .mount(&server)
            .await;
    }
    serve_inventory(&server, &rows).await;

    let plan = prepare(&home, &server, BundleSelection::All(None)).await?;
    let changes = plan.commit(|_| false).await?;
    assert_eq!(
        changes
            .materialized_concurrently
            .into_iter()
            .collect::<HashSet<_>>(),
        HashSet::from([id("linear"), id("slack")])
    );
    assert!(changes.failed_ids.is_empty());
    Ok(())
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn repeated_release_retries_until_staged_and_repairs_the_cache() -> TestResult {
    if std::env::var(ALLOW_HTTP).as_deref() != Ok("1") {
        return run_with_loopback_http(
            "repeated_release_retries_until_staged_and_repairs_the_cache",
        );
    }

    let home = tempfile::tempdir()?;
    let server = MockServer::start().await;
    let store = PluginStore::try_new(home.path().to_owned())?;
    cache_remote(&store, "linear")?;
    let linear = id("linear");
    let receipt = store
        .plugin_base_root(&linear)
        .join(REMOTE_PLUGIN_INSTALL_METADATA_FILE);
    fs::write(receipt.as_path(), "broken")?;

    let release = serve_linear_bundle(&server).await?;
    let mut expired = release.clone();
    expired["release"]["bundle_download_url"] = json!(format!("{}/expired", server.uri()));
    Mock::given(path("/expired"))
        .respond_with(ResponseTemplate::new(403))
        .expect(1)
        .mount(&server)
        .await;
    let rows = [release.clone(), release];
    executor_pages(&server, &[expired], page(&rows, /*next*/ None)).await;

    let manifest = store
        .plugin_root(&linear, "1.0.0")
        .join(".codex-plugin/plugin.json");
    let plan = prepare(&home, &server, BundleSelection::RequiresExecutor).await?;
    assert!(!manifest.as_path().exists());
    assert_eq!(fs::read_to_string(receipt.as_path())?, "broken");

    let changes = plan.commit(|_| false).await?;
    assert_eq!(changes.materialized_plugins, [linear]);
    assert!(changes.failed_ids.is_empty());
    assert_cached(&store, "linear")?;
    assert!(manifest.as_path().is_file());
    Ok(())
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn commit_reports_concurrent_installs_separately() -> TestResult {
    if std::env::var(ALLOW_HTTP).as_deref() != Ok("1") {
        return run_with_loopback_http("commit_reports_concurrent_installs_separately");
    }

    let home = tempfile::tempdir()?;
    let server = MockServer::start().await;
    let row = serve_linear_bundle(&server).await?;
    serve_inventory(&server, &[row]).await;

    let plan = prepare(&home, &server, BundleSelection::All(None)).await?;
    cache_remote(plan.store(), "linear")?;
    let root = plan.store().plugin_root(&id("linear"), "1.0.0");
    write_manifest(root.as_path(), "linear")?;

    let changes = plan.commit(|_| false).await?;
    assert_eq!(changes.materialized_concurrently, [id("linear")]);
    assert!(changes.cache_write_failed);
    assert!(changes.materialized_plugins.is_empty());
    assert!(changes.failed_remote_plugin_ids().is_empty());
    Ok(())
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn executor_installs_implicit_mcp_when_requirement_is_unknown() -> TestResult {
    if std::env::var(ALLOW_HTTP).as_deref() != Ok("1") {
        return run_with_loopback_http(
            "executor_installs_implicit_mcp_when_requirement_is_unknown",
        );
    }

    let home = tempfile::tempdir()?;
    let server = MockServer::start().await;
    let store = PluginStore::try_new(home.path().to_owned())?;
    let old = store.plugin_root(&id("linear"), "0.9.0");
    fs::create_dir_all(old.as_path())?;
    let mut row = serve_linear_bundle(&server).await?;
    row["release"]
        .as_object_mut()
        .unwrap()
        .remove("requires_executor");
    installed()
        .respond_with(page(&[row], /*next*/ None))
        .mount(&server)
        .await;

    let plan = prepare(&home, &server, BundleSelection::RequiresExecutor).await?;
    let changes = plan.commit(|_| false).await?;
    assert_eq!(changes.materialized_plugins, [id("linear")]);
    assert!(!old.as_path().exists());
    assert_cached(&store, "linear")?;
    let config = store.plugin_root(&id("linear"), "1.0.0").join(".mcp.json");
    assert_eq!(fs::read_to_string(config.as_path())?, MCP_CONFIG);
    Ok(())
}

#[cfg(debug_assertions)]
const MCP_CONFIG: &str = r#"{"mcpServers":{"linear":{"command":"linear-server"}}}"#;

#[cfg(debug_assertions)]
fn plugin_bundle(name: &str, with_hooks: bool) -> TestResult<Vec<u8>> {
    let source = tempfile::tempdir()?;
    fs::create_dir(source.path().join(".codex-plugin"))?;
    fs::write(
        source.path().join(".codex-plugin/plugin.json"),
        json!({"name": name, "version": "1.0.0"}).to_string(),
    )?;
    fs::write(source.path().join(".mcp.json"), MCP_CONFIG)?;
    if with_hooks {
        fs::create_dir(source.path().join("hooks"))?;
        fs::write(source.path().join("hooks/hooks.json"), r#"{"hooks":{}}"#)?;
    }
    Ok(crate::plugin_bundle_archive::pack_plugin_bundle_tar_gz(
        source.path(),
        /*max_bytes*/ 4096,
    )?)
}

#[cfg(debug_assertions)]
async fn serve_linear_bundle(server: &MockServer) -> TestResult<Value> {
    Mock::given(path("/bundle"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_bytes(plugin_bundle("linear", /*with_hooks*/ false)?),
        )
        .expect(1)
        .mount(server)
        .await;

    let mut row = plugin("linear");
    row["release"]["bundle_download_url"] = json!(format!("{}/bundle", server.uri()));
    Ok(row)
}

#[cfg(debug_assertions)]
fn workspace_plugin(name: &str, server: &MockServer) -> Value {
    let mut row = plugin(name);
    row["scope"] = json!("WORKSPACE");
    row["discoverability"] = json!("LISTED");
    row["release"]["bundle_download_url"] = json!(format!("{}/bundle", server.uri()));
    row
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn app_server_checks_executor_hooks_once_without_reinstalling() -> TestResult {
    if std::env::var(ALLOW_HTTP).as_deref() != Ok("1") {
        return run_with_loopback_http(
            "app_server_checks_executor_hooks_once_without_reinstalling",
        );
    }
    let home = tempfile::tempdir()?;
    let server = MockServer::start().await;
    Mock::given(path("/bundle"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_bytes(plugin_bundle("linear", /*with_hooks*/ true)?),
        )
        .expect(6)
        .mount(&server)
        .await;
    let plan = async |selection, rows: &[Value]| {
        let _inventory = installed()
            .respond_with(page(rows, /*next*/ None))
            .mount_as_scoped(&server)
            .await;
        prepare(&home, &server, selection).await
    };

    let rows = [workspace_plugin("linear", &server)];
    let plugins = PluginsConfigToml::default();
    let app = BundleSelection::All(Some(&plugins));
    let disabled: PluginsConfigToml = serde_json::from_value(json!({
        "linear@workspace-directory": { "enabled": false }
    }))?;
    let mut remote_disabled = rows.clone();
    remote_disabled[0]["enabled"] = json!(false);
    let ineligible = [
        (BundleSelection::All(None), &rows),
        (BundleSelection::All(Some(&disabled)), &rows),
        (app, &remote_disabled),
    ];
    for (selection, inventory) in ineligible {
        let install = plan(selection, inventory).await?;
        assert_eq!(install.pending_changes().count(), 1);
        assert_eq!(install.staged_hook_bundles().count(), 0);
    }

    // Exec-server publishes while app-server has the same release staged.
    let first = plan(app, &rows).await?;
    assert_eq!(first.staged_hook_bundles().count(), 1);
    let executor = BundleSelection::RequiresExecutor;
    plan(executor, &rows).await?.commit(|_| false).await?;
    let cached = home
        .path()
        .join("plugins/cache/workspace-directory/linear/1.0.0/hooks/hooks.json");
    fs::write(&cached, "changed locally")?;

    for (selection, inventory) in ineligible.into_iter().chain([(executor, &rows)]) {
        let skipped = plan(selection, inventory).await?;
        assert!(skipped.changes_if_no_writes().is_some());
    }

    let second = plan(app, &rows).await?;
    let changes = first.commit(|_| false).await?;
    assert_eq!(
        changes.hook_checks,
        [PluginId::parse("linear@workspace-directory")?]
    );
    assert_eq!(changes.materialized_concurrently, changes.hook_checks);
    assert!(changes.materialized_plugins.is_empty());
    assert!(second.commit(|_| false).await?.hook_checks.is_empty());
    assert_eq!(fs::read_to_string(cached)?, "changed locally");
    assert!(plan(app, &rows).await?.changes_if_no_writes().is_some());
    Ok(())
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn failed_hook_refresh_only_reports_unavailable_releases() -> TestResult {
    if std::env::var(ALLOW_HTTP).as_deref() != Ok("1") {
        return run_with_download_limit(
            "failed_hook_refresh_only_reports_unavailable_releases",
            Some("2"),
        );
    }
    let home = tempfile::tempdir()?;
    let server = MockServer::start().await;
    let store = PluginStore::try_new(home.path().to_owned())?;
    let mut rows = Vec::new();
    for (name, version) in [
        ("current", "1.0.0"),
        ("late", "1.0.0"),
        ("upgrade", "0.9.0"),
        #[cfg(unix)]
        ("linked", "1.0.0"),
    ] {
        let id = PluginId::new(name.into(), REMOTE_WORKSPACE_MARKETPLACE_NAME.into())?;
        let root = store.plugin_base_root(&id);
        write_manifest(root.join(version).as_path(), name)?;
        let remote_id = format!("plugins~{name}");
        store.write_remote_plugin_id(&id, &remote_id)?;
        fs::write(
            root.join(pending_hook_trust_file(&remote_id, version))
                .as_path(),
            "",
        )?;
        #[cfg(unix)]
        if name == "linked" {
            let target = home.path().join(name);
            fs::rename(root.as_path(), &target)?;
            std::os::unix::fs::symlink(target, root.as_path())?;
        }
        let mut row = workspace_plugin(name, &server);
        row["release"]["bundle_size_bytes"] = json!(1024);
        if name == "upgrade" {
            row["release"]["bundle_download_url"] = json!(format!("{}/upgrade", server.uri()));
        }
        rows.push(row);
    }
    let late = PluginId::parse("late@workspace-directory")?;
    let live = store.plugin_base_root(&late);
    let staged = home.path().join("executor");
    fs::rename(live.as_path(), &staged)?;
    Mock::given(path("/upgrade"))
        .respond_with(move |_: &wiremock::Request| {
            fs::rename(&staged, live.as_path()).unwrap();
            ResponseTemplate::new(403)
        })
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(path("/bundle"))
        .respond_with(ResponseTemplate::new(403))
        .expect(rows.len() as u64 - 1)
        .mount(&server)
        .await;
    serve_inventory(&server, &rows).await;

    let plugins = PluginsConfigToml::default();
    let plan = prepare(&home, &server, BundleSelection::All(Some(&plugins))).await?;
    let changes = plan.commit(|_| false).await?;
    assert_eq!(changes.failed_remote_plugin_ids(), ["plugins~upgrade"]);
    assert!(changes.hook_checks.is_empty());
    let current = PluginId::parse("current@workspace-directory")?;
    assert!(pending_hook_trust_root(&store, &current).is_some());
    assert!(pending_hook_trust_root(&store, &late).is_some());
    Ok(())
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn app_server_upgrades_desktop_only_plugins_and_backfills_matching_versions() -> TestResult {
    if std::env::var(ALLOW_HTTP).as_deref() != Ok("1") {
        return run_with_loopback_http(
            "app_server_upgrades_desktop_only_plugins_and_backfills_matching_versions",
        );
    }

    let home = tempfile::tempdir()?;
    let store = PluginStore::try_new(home.path().to_owned())?;
    let old = store.plugin_root(&id("linear"), "0.9.0");
    fs::create_dir_all(old.as_path())?;
    write_manifest(store.plugin_root(&id("slack"), "1.0.0").as_path(), "slack")?;
    let server = MockServer::start().await;
    let mut row = serve_linear_bundle(&server).await?;
    row["release"]["requires_executor"] = json!(false);
    serve_inventory(&server, &[plugin("slack"), row]).await;

    let plan = prepare(&home, &server, BundleSelection::All(None)).await?;
    assert!(old.as_path().exists());
    assert_eq!(store.remote_plugin_id(&id("linear"))?, None);
    let changes = plan.commit(|_| false).await?;
    assert_eq!(changes.materialized_plugins, [id("linear")]);
    assert!(changes.failed_remote_plugin_ids().is_empty());
    assert!(!old.as_path().exists());
    assert_cached(&store, "linear")?;
    assert_cached(&store, "slack")
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn backfill_stages_a_replacement_for_a_mismatched_manifest() -> TestResult {
    if std::env::var(ALLOW_HTTP).as_deref() != Ok("1") {
        return run_with_loopback_http("backfill_stages_a_replacement_for_a_mismatched_manifest");
    }
    let home = tempfile::tempdir()?;
    let server = MockServer::start().await;
    let row = serve_linear_bundle(&server).await?;
    executor_pages(&server, &[row], page(&[], /*next*/ None)).await;
    let store = PluginStore::try_new(home.path().to_owned())?;
    let root = store.plugin_root(&id("linear"), "1.0.0");
    write_manifest(root.as_path(), "other")?;

    let plan = prepare(&home, &server, BundleSelection::RequiresExecutor).await?;
    server.verify().await;
    assert_eq!(store.remote_plugin_id(&id("linear"))?, None);
    let changes = plan.commit(|_| false).await?;
    assert_eq!(changes.materialized_plugins, [id("linear")]);
    assert_cached(&store, "linear")
}

#[tokio::test]
async fn backfill_rechecks_version_and_receipt_at_commit() -> TestResult {
    let home = tempfile::tempdir()?;
    let store = PluginStore::try_new(home.path().to_owned())?;
    let server = MockServer::start().await;
    let names = ["slack", "linear", "github", "removed"];
    serve_inventory(&server, &names.map(plugin)).await;
    for name in names {
        write_manifest(store.plugin_root(&id(name), "1.0.0").as_path(), name)?;
    }

    let plan = prepare(&home, &server, BundleSelection::All(None)).await?;
    assert_eq!(plan.pending_changes().count(), 0);
    assert_eq!(store.remote_plugin_id(&id("github"))?, None);
    store.write_remote_plugin_id(&id("github"), "plugins~github")?;
    store.write_remote_plugin_id(&id("slack"), "plugins~other")?;
    fs::create_dir_all(store.plugin_root(&id("linear"), "2.0.0").as_path())?;
    fs::remove_dir_all(store.plugin_base_root(&id("removed")).as_path())?;
    let changes = plan.commit(|_| false).await?;
    assert!(changes.materialized_plugins.is_empty());
    assert!(changes.receipts_changed);
    assert_eq!(
        changes.failed_ids,
        BTreeSet::from(["plugins~linear".into(), "plugins~removed".into()])
    );
    assert_eq!(
        changes.failed_remote_plugin_ids(),
        ["plugins~linear", "plugins~removed", "plugins~slack"]
    );
    assert_eq!(
        store.remote_plugin_id(&id("slack"))?.as_deref(),
        Some("plugins~other")
    );
    assert_eq!(store.remote_plugin_id(&id("linear"))?, None);
    assert_cached(&store, "github")
}

#[tokio::test]
async fn executor_skips_invalid_ids_and_desktop_only_releases() -> TestResult {
    if cfg!(debug_assertions) && std::env::var(ALLOW_HTTP).as_deref() != Ok("1") {
        return run_with_loopback_http("executor_skips_invalid_ids_and_desktop_only_releases");
    }

    let home = tempfile::tempdir()?;
    let server = MockServer::start().await;
    let store = PluginStore::try_new(home.path().to_owned())?;
    fs::create_dir_all(store.plugin_root(&id("local"), "1.0.0").as_path())?;
    write_manifest(
        store.plugin_root(&id("matching"), "1.0.0").as_path(),
        "matching",
    )?;
    cache_remote(&store, "slack")?;

    let mut slack = plugin("slack");
    slack["id"] = json!("invalid/slack");
    let oversized_id = "x".repeat(MAX_REMOTE_PLUGIN_ID_BYTES + 1);
    let mut oversized = plugin("oversized");
    oversized["id"] = json!(oversized_id);
    let mut local = plugin("local");
    local["release"]["version"] = json!("2.0.0");
    local["release"]["requires_executor"] = json!(false);
    for row in [&mut slack, &mut oversized, &mut local] {
        row["release"]["bundle_download_url"] = json!(format!("{}/bundle", server.uri()));
    }
    executor_pages(
        &server,
        &[slack, oversized, local],
        page(&[plugin("matching")], /*next*/ None),
    )
    .await;
    Mock::given(path("/bundle"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&server)
        .await;

    let plan = prepare(&home, &server, BundleSelection::RequiresExecutor).await?;
    let changes = plan.commit(|_| false).await?;
    assert_eq!(
        changes.failed_remote_plugin_ids(),
        vec!["invalid/slack".to_string(), oversized_id]
    );
    assert!(changes.receipts_changed);
    assert_cached(&store, "matching")?;
    assert!(store.is_installed(&id("local")));
    assert_eq!(store.remote_plugin_id(&id("local"))?, None);
    assert_cached(&store, "slack")
}

#[tokio::test]
async fn failed_last_page_leaves_the_cache_untouched() -> TestResult {
    let home = tempfile::tempdir()?;
    let store = PluginStore::try_new(home.path().to_owned())?;
    cache_remote(&store, "keep")?;
    let server = MockServer::start().await;
    executor_pages(&server, &[plugin("other")], ResponseTemplate::new(500)).await;

    let result = prepare(&home, &server, BundleSelection::RequiresExecutor).await;
    assert!(matches!(result, Err(PrepareError::Catalog(_))));
    assert_cached(&store, "keep")
}

#[tokio::test]
async fn executor_prunes_only_unlisted_remote_plugins() -> TestResult {
    let home = tempfile::tempdir()?;
    let store = PluginStore::try_new(home.path().to_owned())?;
    for name in ["shared", "desktop", "unknown", "stale", "corrupt"] {
        cache_remote(&store, name)?;
    }
    fs::create_dir_all(store.plugin_root(&id("unlisted"), "1.0.0").as_path())?;
    fs::create_dir_all(store.plugin_base_root(&id("empty")).as_path())?;
    let local = PluginId::parse("unlisted@openai")?;
    fs::create_dir_all(store.plugin_root(&local, "local").as_path())?;
    let receipt = store
        .plugin_base_root(&id("corrupt"))
        .join(REMOTE_PLUGIN_INSTALL_METADATA_FILE);
    fs::write(receipt.as_path(), "{")?;

    let mut desktop = plugin("desktop");
    desktop["release"]["version"] = json!("2.0.0");
    desktop["release"]["requires_executor"] = json!(false);
    let mut unknown = plugin("unknown");
    unknown["release"]
        .as_object_mut()
        .unwrap()
        .remove("requires_executor");
    let mut collision = plugin("shared");
    collision["id"] = json!("plugins~other");
    let server = MockServer::start().await;
    let rows = [
        plugin("shared"),
        desktop,
        unknown,
        collision,
        plugin("shared"),
    ];
    executor_pages(&server, &rows[..1], page(&rows[1..], /*next*/ None)).await;

    let plan = prepare(&home, &server, BundleSelection::RequiresExecutor).await?;
    assert_eq!(
        plan.installed_plugins()
            .map(|(_, row)| row.plugin.id.as_str())
            .collect::<Vec<_>>(),
        rows.each_ref().map(|row| row["id"].as_str().unwrap())
    );
    assert!(store.is_installed(&id("stale")));

    let changes = plan.commit(|_| false).await?;
    assert_eq!(changes.failed_ids, BTreeSet::from(["plugins~other".into()]));
    let expected = ["stale", "corrupt", "unlisted", "empty"].map(id);
    let removed = changes.removed.into_iter().collect::<HashSet<_>>();
    assert_eq!(removed, HashSet::from(expected));
    for plugin in removed {
        assert!(!store.plugin_base_root(&plugin).as_path().exists());
    }
    assert!(store.is_installed(&local));
    for name in ["desktop", "unknown", "shared"] {
        assert_cached(&store, name)?;
    }
    Ok(())
}

#[test]
fn commit_returns_before_deleting_detached_backups() -> TestResult {
    let home = tempfile::tempdir()?;
    let store = PluginStore::try_new(home.path().to_owned())?;
    let staging = home
        .path()
        .join("plugins/cache/openai-curated-remote/.remote-plugin-install-staging");
    cache_remote(&store, "linear")?;
    cache_remote(&store, "slack")?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()?;
    runtime.block_on(async {
        let server = MockServer::start().await;
        serve_inventory(&server, &[]).await;
        let plan = prepare(&home, &server, BundleSelection::All(None)).await?;
        let last = plan.pending_changes().last().unwrap().clone();
        let pause = Arc::new(tokio::sync::Mutex::new(()));
        let _hold = Arc::clone(&pause).lock_owned().await;
        let commit = plan.commit(move |id| {
            if *id == last {
                // Queue a blocker after the first removal but before the cleanup batch.
                let pause = Arc::clone(&pause);
                tokio::task::spawn_blocking(move || drop(pause.blocking_lock()));
            }
            false
        });
        let changes = tokio::time::timeout(Duration::from_secs(5), commit).await??;
        assert_eq!(changes.removed.len(), 2);
        for id in &changes.removed {
            assert!(!store.plugin_base_root(id).as_path().exists());
        }
        assert_eq!(fs::read_dir(&staging)?.count(), 2);
        TestResult::Ok(())
    })?;
    drop(runtime);
    assert_eq!(fs::read_dir(staging)?.count(), 0);
    Ok(())
}

#[tokio::test]
async fn prune_rechecks_ownership_at_commit() -> TestResult {
    let home = tempfile::tempdir()?;
    let store = PluginStore::try_new(home.path().to_owned())?;
    cache_remote(&store, "keep")?;
    cache_remote(&store, "repaired")?;
    let repaired = id("repaired");
    let broken = store
        .plugin_base_root(&repaired)
        .join(REMOTE_PLUGIN_INSTALL_METADATA_FILE);
    fs::write(broken.as_path(), "{")?;
    let server = MockServer::start().await;
    serve_inventory(&server, &[]).await;

    let plan = prepare(&home, &server, BundleSelection::All(None)).await?;
    let keep = id("keep");
    assert_eq!(
        plan.pending_changes().collect::<HashSet<_>>(),
        HashSet::from([&keep, &repaired])
    );
    store.write_remote_plugin_id(&repaired, "plugins~repaired")?;
    let receipt = store
        .plugin_base_root(&keep)
        .join(REMOTE_PLUGIN_INSTALL_METADATA_FILE);
    fs::remove_file(receipt.as_path())?;
    let changes = plan.commit(|_| false).await?;
    assert!(changes.removed.is_empty());
    assert!(changes.cleanup_error.is_none());
    assert!(store.is_installed(&keep));
    assert_cached(&store, "repaired")?;
    Ok(())
}

#[cfg(all(unix, debug_assertions))]
#[tokio::test]
async fn upgrade_replaces_only_the_plugin_link() -> TestResult {
    if std::env::var(ALLOW_HTTP).as_deref() != Ok("1") {
        return run_with_loopback_http("upgrade_replaces_only_the_plugin_link");
    }
    let home = tempfile::tempdir()?;
    let target = tempfile::tempdir()?;
    let store = PluginStore::try_new(target.path().to_owned())?;
    cache_remote(&store, "stale")?;
    fs::create_dir(home.path().join("plugins"))?;
    let cache = home.path().join("plugins/cache");
    std::os::unix::fs::symlink(store.root().as_path(), &cache)?;
    let local = home.path().join("local");
    fs::create_dir_all(local.join("0.9.0"))?;
    let link = store.plugin_base_root(&id("linear"));
    std::os::unix::fs::symlink(&local, link.as_path())?;

    let server = MockServer::start().await;
    let row = serve_linear_bundle(&server).await?;
    installed()
        .and(query_param("includeDisplayAssets", "false"))
        .respond_with(page(&[row], /*next*/ None))
        .mount(&server)
        .await;
    let plan = prepare(&home, &server, BundleSelection::RequiresExecutor).await?;
    assert!(link.as_path().is_symlink());
    let changes = plan.commit(|_| false).await?;
    assert!(changes.failed_remote_plugin_ids().is_empty());
    assert_eq!(changes.materialized_plugins, [id("linear")]);
    assert_eq!(changes.removed, [id("stale")]);
    assert!(cache.is_symlink());
    assert!(!link.as_path().is_symlink());
    assert_cached(&store, "linear")?;
    assert!(local.join("0.9.0").is_dir());
    assert!(!local.join(REMOTE_PLUGIN_INSTALL_METADATA_FILE).exists());
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn backfill_follows_the_current_link_for_a_matching_version() -> TestResult {
    let home = tempfile::tempdir()?;
    let server = MockServer::start().await;
    let store = PluginStore::try_new(home.path().to_owned())?;
    let link = store.plugin_base_root(&id("linear"));
    let original = home.path().join("original");
    let replacement = home.path().join("replacement");
    fs::create_dir_all(link.as_path().parent().unwrap())?;
    write_manifest(&original.join("1.0.0"), "linear")?;
    write_manifest(&replacement.join("1.0.0"), "linear")?;
    std::os::unix::fs::symlink(&original, link.as_path())?;
    serve_inventory(&server, &[plugin("linear")]).await;

    let plan = prepare(&home, &server, BundleSelection::All(None)).await?;
    fs::remove_file(link.as_path())?;
    std::os::unix::fs::symlink(&replacement, link.as_path())?;
    let changes = plan.commit(|_| false).await?;
    assert!(changes.receipts_changed);
    assert!(changes.materialized_plugins.is_empty());
    assert!(changes.failed_remote_plugin_ids().is_empty());
    assert!(!original.join(REMOTE_PLUGIN_INSTALL_METADATA_FILE).exists());
    assert_eq!(fs::read_link(link.as_path())?, replacement);
    assert_cached(&store, "linear")
}

#[cfg(unix)]
#[tokio::test]
async fn reconcile_backfills_and_prunes_through_a_symlinked_marketplace() -> TestResult {
    let home = tempfile::tempdir()?;
    let other = tempfile::tempdir()?;
    let remote = PluginStore::try_new(other.path().to_owned())?;
    for name in ["keep", "stale"] {
        write_manifest(remote.plugin_root(&id(name), "1.0.0").as_path(), name)?;
    }
    let cache = home.path().join("plugins/cache");
    fs::create_dir_all(&cache)?;
    std::os::unix::fs::symlink(
        remote.root().join(REMOTE_GLOBAL_MARKETPLACE_NAME).as_path(),
        cache.join(REMOTE_GLOBAL_MARKETPLACE_NAME),
    )?;
    let server = MockServer::start().await;
    serve_inventory(&server, &[plugin("keep")]).await;

    let plan = prepare(&home, &server, BundleSelection::All(None)).await?;
    let changes = plan.commit(|_| false).await?;
    assert_eq!(changes.removed, [id("stale")]);
    assert!(!remote.plugin_base_root(&id("stale")).as_path().exists());
    assert!(changes.failed_remote_plugin_ids().is_empty());
    assert!(changes.cleanup_error.is_none());
    assert_cached(&remote, "keep")
}

fn id(name: &str) -> PluginId {
    PluginId::new(name.into(), REMOTE_GLOBAL_MARKETPLACE_NAME.into()).unwrap()
}

fn write_manifest(root: &Path, name: &str) -> TestResult {
    let dir = root.join(".codex-plugin");
    fs::create_dir_all(&dir)?;
    fs::write(dir.join("plugin.json"), json!({"name": name}).to_string())?;
    Ok(())
}

fn cache_remote(store: &PluginStore, name: &str) -> TestResult {
    fs::create_dir_all(store.plugin_root(&id(name), "1.0.0").as_path())?;
    store.write_remote_plugin_id(&id(name), &format!("plugins~{name}"))?;
    Ok(())
}

fn assert_cached(store: &PluginStore, name: &str) -> TestResult {
    let id = id(name);
    assert_eq!(store.active_plugin_version(&id).as_deref(), Some("1.0.0"));
    let owner = store.remote_plugin_id(&id)?;
    assert_eq!(owner, Some(format!("plugins~{name}")));
    Ok(())
}

fn plugin(name: &str) -> Value {
    json!({
        "id": format!("plugins~{name}"), "name": name, "scope": "GLOBAL", "enabled": true,
        "installation_policy": "AVAILABLE", "authentication_policy": "ON_USE",
        "release": {
            "version": "1.0.0", "requires_executor": true, "requires_local_executor": false,
            "display_name": name, "description": "test", "interface": {}
        }
    })
}

fn page(plugins: &[Value], next: Option<&str>) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "plugins": plugins, "pagination": {"next_page_token": next}
    }))
}

fn installed() -> wiremock::MockBuilder {
    Mock::given(method("GET"))
        .and(path("/backend-api/ps/plugins/installed"))
        .and(query_param_is_missing("requiresExecutor"))
        .and(query_param_is_missing("scope"))
        .and(query_param("includeDownloadUrls", "true"))
}

async fn serve_inventory(server: &MockServer, rows: &[Value]) {
    installed()
        .and(query_param_is_missing("includeDisplayAssets"))
        .respond_with(page(rows, /*next*/ None))
        .mount(server)
        .await;
}

async fn executor_pages(server: &MockServer, first: &[Value], last: ResponseTemplate) {
    let request = || installed().and(query_param("includeDisplayAssets", "false"));
    request()
        .and(query_param_is_missing("pageToken"))
        .respond_with(page(first, Some("next")))
        .expect(1)
        .mount(server)
        .await;
    request()
        .and(query_param("pageToken", "next"))
        .respond_with(last)
        .expect(1)
        .mount(server)
        .await;
}

async fn prepare(
    home: &TempDir,
    server: &MockServer,
    selection: BundleSelection<'_>,
) -> Result<PreparedReconcile, PrepareError> {
    let config = RemotePluginServiceConfig::new(
        format!("{}/backend-api", server.uri()),
        HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
        /*product_sku*/ None,
    );
    let auth = CodexAuth::create_dummy_chatgpt_auth_for_testing();
    let gate = crate::store::RemoteCacheGate::new(home.path().to_owned());
    PreparedReconcile::prepare(gate.acquire().await?, &config, &auth, selection).await
}

// Isolate the debug-only loopback HTTP override from other tests in the process.
const ALLOW_HTTP: &str = "CODEX_TEST_ALLOW_HTTP_REMOTE_PLUGIN_BUNDLE_DOWNLOADS";

fn run_with_loopback_http(test: &str) -> TestResult {
    run_with_download_limit(test, /*limit*/ None)
}

fn run_with_download_limit(test: &str, limit: Option<&str>) -> TestResult {
    let mut command = std::process::Command::new(std::env::current_exe()?);
    command.env_remove("CODEX_MAX_PARALLEL_PLUGIN_DOWNLOADS");
    if let Some(limit) = limit {
        command.env("CODEX_MAX_PARALLEL_PLUGIN_DOWNLOADS", limit);
    }
    let output = command
        .args(["--exact", &format!("reconcile::tests::{test}")])
        .env(ALLOW_HTTP, "1")
        .output()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}
