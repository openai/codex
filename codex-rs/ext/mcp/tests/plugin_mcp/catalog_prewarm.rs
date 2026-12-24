//! Cloud plugin publication and first-turn admission during startup prewarm.

use super::*;
use codex_core::CloudCatalogRefreshPolicy;
use codex_protocol::protocol::EventMsg;
use core_test_support::wait_for_event;
use pretty_assertions::assert_eq;

#[derive(Default)]
struct PausedPluginList {
    calls: AtomicUsize,
    paused: [PausedLookup; 2],
}

#[derive(Default)]
struct PausedLookup {
    done: tokio_util::sync::CancellationToken,
    started: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

impl PluginProvider for PausedPluginList {
    fn list(&self, _query: PluginListQuery) -> PluginProviderFuture<'_, PluginCatalog> {
        Box::pin(async move {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            if let Some(lookup) = self.paused.get(call) {
                let _done = lookup.done.clone().drop_guard();
                lookup.started.notify_one();
                lookup.release.notified().await;
            }
            Ok(PluginCatalog {
                entries: vec![PluginCatalogEntry {
                    id: PluginIdentity::Remote {
                        remote_plugin_id: "plugin_notes".into(),
                    },
                    enabled: true,
                    display_name: "Cloud Notes".into(),
                    version: "1".into(),
                    mcp_servers: Default::default(),
                    connector_ids: Vec::new(),
                    locations: Vec::new(),
                }],
                ..Default::default()
            })
        })
    }
}

#[test]
fn catalog_prewarm_publishes_after_the_old_deadline_while_idle() -> anyhow::Result<()> {
    run_test_with_large_stack("idle-catalog-prewarm", || {
        catalog_prewarm_lookup(PrewarmOutcome::Publish)
    })
}

#[test]
fn catalog_prewarm_delegation_preempts_unpublished_lookup_and_lists_again() -> anyhow::Result<()> {
    run_test_with_large_stack("turn-catalog-prewarm", || {
        catalog_prewarm_lookup(PrewarmOutcome::Delegate)
    })
}

#[test]
fn catalog_prewarm_shutdown_cancels_idle_lookup() -> anyhow::Result<()> {
    run_test_with_large_stack("shutdown-catalog-prewarm", || {
        catalog_prewarm_lookup(PrewarmOutcome::ShutdownIdlePrewarm)
    })
}

#[test]
fn catalog_prewarm_shutdown_cancels_ordinary_refresh() -> anyhow::Result<()> {
    run_test_with_large_stack("shutdown-catalog-refresh", || {
        catalog_prewarm_lookup(PrewarmOutcome::ShutdownOrdinaryRefresh)
    })
}

#[derive(Clone, Copy)]
enum PrewarmOutcome {
    Publish,
    Delegate,
    ShutdownIdlePrewarm,
    ShutdownOrdinaryRefresh,
}

async fn catalog_prewarm_lookup(outcome: PrewarmOutcome) -> anyhow::Result<()> {
    use std::time::Duration;
    use tokio::time::timeout;
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let provider = Arc::new(PausedPluginList::default());
    let mut extensions = ExtensionRegistryBuilder::new();
    install_plugin_providers(
        &mut extensions,
        PluginProviders::new(Arc::new(ExecutorPluginProvider::new(Arc::new(
            EnvironmentManager::default_for_tests(),
        ))))
        .with_cloud_provider(provider.clone()),
    );
    let test = test_codex()
        .with_extensions(Arc::new(extensions.build()))
        .with_config(|config| {
            assert!(config.features.enable(Feature::Plugins).is_ok());
        })
        .build(&server)
        .await?;
    if matches!(outcome, PrewarmOutcome::Publish | PrewarmOutcome::Delegate) {
        mount_sse_sequence(
            &server,
            vec![sse(vec![
                ev_response_created("r"),
                ev_assistant_message("m", "ok"),
                ev_completed("r"),
            ])],
        )
        .await;
    }
    let state = test
        .codex
        .thread_extension_data()
        .get::<PluginsThreadState>()
        .context("missing plugins")?;

    // An ordinary refresh stands in for startup work holding the same lock.
    let mut lock_holder = Box::pin(
        test.codex
            .refresh_cloud_plugins(CloudCatalogRefreshPolicy::Standard),
    );
    tokio::select! {
        result = &mut lock_holder => panic!("expected paused list: {result:?}"),
        started = timeout(Duration::from_secs(5), provider.paused[0].started.notified()) => started?,
    }
    if matches!(outcome, PrewarmOutcome::ShutdownOrdinaryRefresh) {
        timeout(Duration::from_secs(5), async {
            tokio::try_join!(lock_holder, async {
                test.codex.shutdown_and_wait().await?;
                Ok(())
            })?;
            test.codex
                .refresh_cloud_plugins(CloudCatalogRefreshPolicy::Standard)
                .await
        })
        .await
        .context("shutdown must stop current and future refreshes")??;
        assert!(provider.paused[0].done.is_cancelled());
        assert!(state.cloud_catalog().is_none());
        assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
        return Ok(());
    }

    let budget = Duration::from_secs(2);
    let mut prewarm = Box::pin(
        test.codex
            .refresh_cloud_plugins(CloudCatalogRefreshPolicy::ExtendWhileIdle { budget }),
    );
    assert!(futures::poll!(&mut prewarm).is_pending());
    tokio::time::sleep(budget).await;
    assert!(futures::poll!(&mut prewarm).is_pending());
    drop(lock_holder);
    assert!(provider.paused[0].done.is_cancelled());

    tokio::select! {
        result = &mut prewarm => panic!("expected a lookup after the old deadline: {result:?}"),
        started = timeout(Duration::from_secs(5), provider.paused[1].started.notified()) => started?,
    }
    assert!(state.cloud_catalog().is_none());
    match outcome {
        PrewarmOutcome::Publish => {
            provider.paused[1].release.notify_one();
            prewarm.await?;
            assert!(state.cloud_catalog().is_some());
            test.submit_text_turn("delegate").await?;
        }
        PrewarmOutcome::Delegate => {
            // Keep the lookup paused until the turn is admitted. Polling prewarm
            // concurrently would let its lookup budget expire before admission on
            // a slow runner, instead of testing cancellation by the turn.
            let admission = timeout(Duration::from_secs(5), test.start_text_turn("delegate")).await;
            assert!(
                matches!(admission, Ok(Ok(()))),
                "turn admission must succeed while the lookup is paused: {admission:?}"
            );
            let std::task::Poll::Ready(result) = futures::poll!(&mut prewarm) else {
                panic!("turn admission must cancel idle prewarm");
            };
            assert!(
                result.is_ok(),
                "cancellation must complete prewarm successfully: {result:?}"
            );
            assert!(provider.paused[1].done.is_cancelled());
            wait_for_event(&test.codex, |ev| matches!(ev, EventMsg::TurnComplete(_))).await;
        }
        PrewarmOutcome::ShutdownIdlePrewarm => {
            tokio::try_join!(prewarm, async {
                test.codex.shutdown_and_wait().await?;
                Ok(())
            })?;
            assert!(provider.paused[1].done.is_cancelled());
            assert!(state.cloud_catalog().is_none());
            return Ok(());
        }
        PrewarmOutcome::ShutdownOrdinaryRefresh => unreachable!("tested before idle prewarm"),
    }
    let catalog = state
        .cloud_catalog()
        .context("expected published plugins")?;
    assert_eq!(catalog.entries[0].display_name, "Cloud Notes");
    assert_eq!(
        provider.calls.load(Ordering::SeqCst),
        if matches!(outcome, PrewarmOutcome::Publish) {
            2
        } else {
            3
        }
    );
    test.codex.shutdown_and_wait().await?;
    Ok(())
}
