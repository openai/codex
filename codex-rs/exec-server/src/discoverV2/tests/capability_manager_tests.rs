//! Covers bounded context caching, shared initialization, cancellation retry, and cached warnings.

use super::*;
use crate::DiscoverV2CapabilitiesRequest;
use crate::discover_v2::capability_locations::tests::request;
use crate::discover_v2::capability_locations::tests::write;
use codex_plugin_materialization::reconcile::PreparedReconcile;
use codex_protocol::models::PermissionProfile;
use codex_utils_path_uri::PathUri;
use futures::FutureExt;
use pretty_assertions::assert_eq;

impl CapabilityManager {
    pub(in crate::discover_v2) async fn get_or_refresh_discovery(
        self: &Arc<Self>,
        request: DiscoverV2CapabilitiesRequest,
    ) -> io::Result<Arc<DiscoverV2CapabilitiesResponse>> {
        self.discover(request.sandbox, request.force_reload).await
    }

    // Supply fixture paths through the existing cell, without production override state.
    pub(crate) async fn seed_prewarmed_locations(
        self: &Arc<Self>,
        request: CapabilityLocationRequest,
    ) -> io::Result<()> {
        self.prewarmed_locations
            .get_or_try_init(|| async {
                let locations = prewarm_locations(&self.file_system, &request).await?;
                Ok::<_, io::Error>((request, locations))
            })
            .await?;
        self.prewarm_locations().await.map(|_| ())
    }
}

async fn setup() -> anyhow::Result<(tempfile::TempDir, Arc<CapabilityManager>)> {
    let directory = tempfile::tempdir()?;
    write(
        directory.path(),
        "codex/skills/demo/SKILL.md",
        "---\nname: demo\ndescription: original\n---\nbody never cached",
    )?;
    let request = request(&std::fs::canonicalize(directory.path())?)?;
    let file_system = LocalFileSystem::unsandboxed();
    let manager = CapabilityManager::new(file_system);
    manager.seed_prewarmed_locations(request).await?;
    capability_watchers::tests::stop_listener(&manager).await?;
    Ok((directory, manager))
}

#[tokio::test]
async fn discovery_responses_are_cached_by_sandbox_context() -> anyhow::Result<()> {
    let (directory, manager) = setup().await?;
    let (first_locations, second_locations) =
        tokio::try_join!(manager.prewarm_locations(), manager.prewarm_locations())?;
    assert!(std::ptr::eq(first_locations, second_locations));
    let cwd = PathUri::from_host_native_path(directory.path().join("project"))?;
    let other_cwd = PathUri::from_host_native_path(directory.path().join("other"))?;
    let params = DiscoverV2CapabilitiesRequest {
        force_reload: false,
        cwd: cwd.clone(),
        sandbox: None,
    };
    let first = manager.get_or_refresh_discovery(params.clone()).await?;
    assert_eq!(first.skills.len(), 1);
    let snapshot = manager
        .location_snapshot()
        .await
        .ok_or_else(|| anyhow::anyhow!("missing snapshot"))?;
    let other = manager
        .get_or_refresh_discovery(DiscoverV2CapabilitiesRequest {
            cwd: other_cwd.clone(),
            ..params.clone()
        })
        .await?;
    assert!(Arc::ptr_eq(&first, &other));

    // The full sandbox context, including its own cwd, still identifies a separate cache.
    let mut previous = Arc::clone(&first);
    for index in 0..MAX_CACHED_SANDBOX_CONTEXTS {
        let sandbox_cwd = cwd.join(&format!("context-{index}"))?;
        let sandbox = DiscoverV2CapabilitiesRequest {
            sandbox: Some(FileSystemSandboxContext::from_permission_profile(
                PermissionProfile::Disabled,
                sandbox_cwd,
            )),
            ..params.clone()
        };
        let response = manager.get_or_refresh_discovery(sandbox.clone()).await?;
        assert_eq!(response, previous);
        assert!(!Arc::ptr_eq(&response, &previous));
        assert!(Arc::ptr_eq(
            &response,
            &manager.get_or_refresh_discovery(sandbox).await?
        ));
        previous = response;
    }
    assert_eq!(
        snapshot.sandbox_discoveries.lock().await.len(),
        MAX_CACHED_SANDBOX_CONTEXTS
    );
    // The oldest context is evicted, but its previously returned response stays valid.
    let reloaded = manager.get_or_refresh_discovery(params).await?;
    assert_eq!(reloaded, first);
    assert!(!Arc::ptr_eq(&reloaded, &first));
    assert_eq!(
        snapshot.sandbox_discoveries.lock().await.len(),
        MAX_CACHED_SANDBOX_CONTEXTS
    );
    Ok(())
}

#[tokio::test]
async fn forced_discovery_reads_new_skills_before_the_watcher_runs() -> anyhow::Result<()> {
    let (directory, manager) = setup().await?;
    let params = DiscoverV2CapabilitiesRequest {
        force_reload: false,
        cwd: PathUri::from_host_native_path(directory.path())?,
        sandbox: None,
    };
    let original = manager.get_or_refresh_discovery(params.clone()).await?;
    write(
        directory.path(),
        "codex/skills/added/SKILL.md",
        "---\nname: added\ndescription: new skill\n---\n",
    )?;
    assert!(Arc::ptr_eq(
        &original,
        &manager.get_or_refresh_discovery(params.clone()).await?,
    ));

    let refreshed = manager
        .get_or_refresh_discovery(DiscoverV2CapabilitiesRequest {
            force_reload: true,
            ..params.clone()
        })
        .await?;
    assert!(refreshed.skills.iter().any(|skill| skill.name == "added"));
    assert!(Arc::ptr_eq(
        &refreshed,
        &manager.get_or_refresh_discovery(params).await?,
    ));
    Ok(())
}

#[test]
fn cancelled_initialization_retries_and_warning_responses_are_cached() -> anyhow::Result<()> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()?
        .block_on(async {
            let (directory, manager) = setup().await?;
            let params = DiscoverV2CapabilitiesRequest {
                force_reload: false,
                cwd: PathUri::from_host_native_path(directory.path().join("project"))?,
                sandbox: None,
            };
            let snapshot = manager
                .location_snapshot()
                .await
                .ok_or_else(|| anyhow::anyhow!("missing snapshot"))?;
            // Hold the only blocking worker so discovery's filesystem read cannot finish early.
            // Dropping the sender also releases the worker if an assertion unwinds.
            let (release, wait) = std::sync::mpsc::channel::<()>();
            let (started, ready) = tokio::sync::oneshot::channel();
            let blocker = tokio::task::spawn_blocking(move || {
                let _ = started.send(());
                let _ = wait.recv();
            });
            ready.await?;
            let mut first = Box::pin(manager.get_or_refresh_discovery(params.clone()));
            assert!(futures::poll!(&mut first).is_pending());
            let discovery = snapshot
                .sandbox_discoveries
                .lock()
                .await
                .first()
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("missing sandbox discovery"))?;
            let mut second = Box::pin(manager.get_or_refresh_discovery(params.clone()));
            assert!(futures::poll!(&mut second).is_pending());
            assert!(discovery.response.get().is_none());
            assert!(snapshot.sandbox_discoveries.try_lock().is_ok());
            // Cancel the initializer; the waiting request must be able to initialize instead.
            drop(first);
            drop(release);
            blocker.await?;
            let original = second.await?;
            assert_eq!(original.skills.len(), 1);
            assert!(Arc::ptr_eq(
                &original,
                &manager.get_or_refresh_discovery(params.clone()).await?,
            ));

            write(
                directory.path(),
                "codex/skills/demo/SKILL.md",
                "invalid skill metadata",
            )?;
            // Invalidation drops entries instead of overwriting their initialized responses.
            snapshot.sandbox_discoveries.lock().await.clear();
            let (partial, concurrent) = tokio::try_join!(
                manager.get_or_refresh_discovery(params.clone()),
                manager.get_or_refresh_discovery(params.clone()),
            )?;
            assert!(Arc::ptr_eq(&partial, &concurrent));
            assert!(partial.skills.is_empty());
            assert!(!partial.warnings.is_empty());
            assert!(Arc::ptr_eq(
                &partial,
                &manager.get_or_refresh_discovery(params.clone()).await?
            ));

            write(
                directory.path(),
                "codex/skills/demo/SKILL.md",
                "---\nname: demo\ndescription: recovered\n---\n",
            )?;
            assert!(Arc::ptr_eq(
                &partial,
                &manager.get_or_refresh_discovery(params.clone()).await?
            ));
            snapshot.sandbox_discoveries.lock().await.clear();
            let recovered = manager.get_or_refresh_discovery(params.clone()).await?;
            assert!(recovered.warnings.is_empty());
            assert_eq!(
                recovered
                    .skills
                    .iter()
                    .map(|skill| skill.description.as_str())
                    .collect::<Vec<_>>(),
                vec!["recovered"]
            );
            assert!(Arc::ptr_eq(
                &recovered,
                &manager.get_or_refresh_discovery(params).await?
            ));
            Ok(())
        })
}

#[tokio::test]
async fn discovery_refreshes_remote_identity_when_the_version_is_unchanged() -> anyhow::Result<()> {
    let (directory, manager) = setup().await?;
    let root = directory.path().join("codex/plugins/cache/team/demo");
    let manifest = "1.10.0/.codex-plugin/plugin.json";
    let receipt = codex_core_plugin_common::installed::REMOTE_PLUGIN_INSTALL_METADATA_FILE;
    write(&root, manifest, r#"{"name":"original"}"#)?;
    write(
        &root,
        receipt,
        r#"{"schema_version":1,"remote_plugin_id":"plugins~original"}"#,
    )?;
    manager.refresh_locations().await;

    // Both directory metadata reads will see the replacement.
    write(&root, manifest, r#"{"name":"replacement"}"#)?;
    write(
        &root,
        receipt,
        r#"{"schema_version":1,"remote_plugin_id":"plugins~replacement"}"#,
    )?;
    let response = manager
        .discover(/*sandbox*/ None, /*force_reload*/ false)
        .await?;
    let plugin = &response.plugins[0];
    assert_eq!(plugin.display_name, "replacement");
    assert_eq!(
        plugin.remote_plugin_id.as_deref(),
        Some("plugins~replacement")
    );
    assert!(response.warnings.is_empty());
    Ok(())
}

#[test]
fn discovery_refreshes_locations_after_remote_plugin_replacement() -> anyhow::Result<()> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()?
        .block_on(async {
            let (directory, manager) = setup().await?;
            let root = directory.path().join("codex/plugins/cache/team/demo");
            write(
                &root,
                "1.10.0/.codex-plugin/plugin.json",
                crate::discover_v2::capability_locations::tests::MANIFEST,
            )?;
            write(
                &root,
                codex_core_plugin_common::installed::REMOTE_PLUGIN_INSTALL_METADATA_FILE,
                r#"{"schema_version":1,"remote_plugin_id":"plugins~demo"}"#,
            )?;
            manager.refresh_locations().await;

            // Complete the initial metadata reads without polling discovery again.
            let (release, wait) = std::sync::mpsc::channel::<()>();
            let blocker = tokio::task::spawn_blocking(move || {
                let _ = wait.recv();
            });
            let mut discovery =
                Box::pin(manager.discover(/*sandbox*/ None, /*force_reload*/ false));
            assert!(futures::poll!(&mut discovery).is_pending());
            drop(release);
            blocker.await?;
            tokio::task::spawn_blocking(|| {}).await?;
            std::fs::rename(root.join("1.10.0"), root.join("2.0.0"))?;

            let response = discovery.await?;
            assert_eq!(response.plugins[0].version, "2.0.0");
            assert!(response.warnings.is_empty());
            let cached = manager
                .discover(/*sandbox*/ None, /*force_reload*/ false)
                .await?;
            assert!(Arc::ptr_eq(&response, &cached));
            Ok(())
        })
}

#[tokio::test]
async fn reconcile_without_writes_does_not_wait_for_discovery() -> anyhow::Result<()> {
    let (directory, manager) = setup().await?;
    let plan = prepare_plugins(directory.path().join("codex"), &[]).await?;
    let _reader = manager.plugin_cache_lock.read().await;
    let _refresh = manager.location_refresh_lock.try_acquire()?;
    assert_eq!(
        manager.commit_plugins(plan).now_or_never(),
        Some(Ok(crate::PluginReconcileResponse::default()))
    );
    Ok(())
}

#[tokio::test]
async fn discovery_waits_for_commit_even_after_disconnect() -> anyhow::Result<()> {
    let (directory, manager) = setup().await?;
    let plan = prepare_demo_removal(directory.path(), &manager).await?;

    // Admit the commit, then drop the caller before the spawned task runs.
    let mut caller = Box::pin(manager.commit_plugins(plan));
    assert!(futures::poll!(&mut caller).is_pending());
    drop(caller);

    let mut discovery = Box::pin(manager.discover(/*sandbox*/ None, /*force_reload*/ false));
    assert!(futures::poll!(&mut discovery).is_pending());
    assert!(discovery.await?.plugins.is_empty());
    Ok(())
}

#[tokio::test]
async fn cleanup_scan_failure_without_changes_preserves_cached_discovery() -> anyhow::Result<()> {
    let (directory, manager) = setup().await?;
    let cached = manager
        .discover(/*sandbox*/ None, /*force_reload*/ false)
        .await?;
    write(
        directory.path(),
        "codex/plugins/cache/workspace-shared-with-me",
        "not a directory",
    )?;
    let plan = prepare_plugins(directory.path().join("codex"), &[]).await?;

    assert!(manager.commit_plugins(plan).await.is_err());
    let next = manager
        .discover(/*sandbox*/ None, /*force_reload*/ false)
        .await?;
    assert!(Arc::ptr_eq(&cached, &next));
    Ok(())
}

#[tokio::test]
async fn partial_cleanup_invalidates_cached_discovery() -> anyhow::Result<()> {
    let (directory, manager) = setup().await?;
    // Scanning this marketplace fails after demo has been marked for removal.
    write(
        directory.path(),
        "codex/plugins/cache/workspace-shared-with-me",
        "not a directory",
    )?;
    let plan = prepare_demo_removal(directory.path(), &manager).await?;

    assert!(manager.commit_plugins(plan).await.is_err());
    let discovery = manager
        .discover(/*sandbox*/ None, /*force_reload*/ false)
        .await?;
    assert!(discovery.plugins.is_empty());
    Ok(())
}

#[tokio::test]
async fn receipt_backfill_refreshes_the_discovered_remote_id() -> anyhow::Result<()> {
    let (directory, manager) = setup().await?;
    let home = directory.path().join("codex");
    write(
        &home,
        "plugins/cache/openai-curated-remote/demo/1.10.0/.codex-plugin/plugin.json",
        crate::discover_v2::capability_locations::tests::MANIFEST,
    )?;
    let before = manager
        .discover(/*sandbox*/ None, /*force_reload*/ true)
        .await?;
    assert_eq!(before.plugins[0].remote_plugin_id, None);
    let plugins = [serde_json::json!({
        "id": "plugins~demo", "name": "demo", "scope": "GLOBAL", "enabled": true,
        "installation_policy": "AVAILABLE", "authentication_policy": "ON_USE",
        "release": {
            "version": "1.10.0", "requires_executor": true,
            "display_name": "Demo", "description": "test", "interface": {}
        }
    })];
    let plan = prepare_plugins(home, &plugins).await?;
    assert_eq!(
        manager.commit_plugins(plan).await,
        Ok(crate::PluginReconcileResponse {
            changed: true,
            failed_remote_plugin_ids: vec![],
        })
    );
    let after = manager
        .discover(/*sandbox*/ None, /*force_reload*/ false)
        .await?;
    assert_eq!(
        after.plugins[0].remote_plugin_id.as_deref(),
        Some("plugins~demo")
    );
    Ok(())
}

#[tokio::test]
async fn repeated_preparation_failures_preserve_cached_discovery() -> anyhow::Result<()> {
    let (directory, manager) = setup().await?;
    let cached = manager
        .discover(/*sandbox*/ None, /*force_reload*/ false)
        .await?;
    let id = "x".repeat(codex_core_plugin_common::installed::MAX_REMOTE_PLUGIN_ID_BYTES + 1);
    let plugins = [serde_json::json!({
        "id": id, "name": "demo", "scope": "GLOBAL", "enabled": true,
        "installation_policy": "AVAILABLE", "authentication_policy": "ON_USE",
        "release": {
            "version": "1.0.0", "requires_executor": true,
            "display_name": "Demo", "description": "test", "interface": {}
        }
    })];
    for _ in 0..2 {
        let plan = prepare_plugins(directory.path().join("codex"), &plugins).await?;
        assert_eq!(
            manager.commit_plugins(plan).await,
            Ok(crate::PluginReconcileResponse {
                changed: false,
                failed_remote_plugin_ids: vec![id.clone()],
            })
        );
        let next = manager
            .discover(/*sandbox*/ None, /*force_reload*/ false)
            .await?;
        assert!(Arc::ptr_eq(&cached, &next));
    }
    Ok(())
}

async fn prepare_demo_removal(
    directory: &std::path::Path,
    manager: &Arc<CapabilityManager>,
) -> anyhow::Result<PreparedReconcile> {
    use crate::discover_v2::capability_locations::tests::MANIFEST;
    use codex_core_plugin_common::plugin_id::PluginId;
    use codex_plugin_materialization::store::PluginStore;

    let home = directory.join("codex");
    let store = PluginStore::try_new(home.clone())?;
    let demo = PluginId::parse("demo@workspace-directory")?;
    let root = store.plugin_root(&demo, "1.10.0");
    write(root.as_path(), ".codex-plugin/plugin.json", MANIFEST)?;
    store.write_remote_plugin_id(&demo, "plugins~demo")?;
    let plan = prepare_plugins(home, &[]).await?;

    // The prepared writer still permits discovery of the old entry.
    let cached = manager
        .discover(/*sandbox*/ None, /*force_reload*/ true)
        .await?;
    assert_eq!(cached.plugins.len(), 1);
    Ok(plan)
}

async fn prepare_plugins(
    home: std::path::PathBuf,
    plugins: &[serde_json::Value],
) -> anyhow::Result<PreparedReconcile> {
    use codex_http_client::HttpClientFactory;
    use codex_http_client::OutboundProxyPolicy;
    use codex_plugin_materialization::reconcile::BundleSelection;
    use codex_plugin_materialization::remote::RemotePluginServiceConfig;
    use codex_plugin_materialization::store::RemoteCacheGate;

    let server = wiremock::MockServer::start().await;
    let inventory = serde_json::json!({"plugins": plugins, "pagination": {}});
    wiremock::Mock::given(wiremock::matchers::path("/ps/plugins/installed"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(inventory))
        .mount(&server)
        .await;
    let client = HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault);
    let config = RemotePluginServiceConfig::new(server.uri(), client, /*product_sku*/ None);
    let auth = codex_login::CodexAuth::create_dummy_chatgpt_auth_for_testing();
    let writer = RemoteCacheGate::new(home).acquire().await?;
    Ok(
        PreparedReconcile::prepare(writer, &config, &auth, BundleSelection::RequiresExecutor)
            .await?,
    )
}
