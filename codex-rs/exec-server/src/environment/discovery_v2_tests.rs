//! Version compatibility gates discovery RPCs; supported clients retain transport recovery.

use super::DiscoverV2CapabilitiesRequest;
use super::DiscoverV2CapabilitiesResponse;
use super::Environment;
use crate::CAPABILITIES_DISCOVER_V2_METHOD;
use crate::ExecutorPluginReconciliation::Background;
use crate::ExecutorPluginReconciliation::Blocking;
use crate::ExecutorPluginReconciliation::Disabled;
use crate::PLUGIN_RECONCILE_METHOD;
use crate::client_api::ExecServerTransportParams;
use codex_config::ScopedSkillsConfig;
use codex_http_client::HttpClientFactory;
use codex_http_client::OutboundProxyPolicy;
use codex_utils_path_uri::PathUri;
use futures::SinkExt;
use futures::StreamExt;
use pretty_assertions::assert_eq;
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use tokio_tungstenite::accept_async;
use tokio_tungstenite::tungstenite::Message;
use tokio_util::task::AbortOnDropHandle;

#[test_case::test_case("0.164.0", true; "minimum_stable")]
#[test_case::test_case("0.168.0+build", true; "newer_stable")]
#[test_case::test_case("0.163.0", false; "older")]
#[test_case::test_case("0.164.0-alpha.1", false; "prerelease_before_cutoff")]
#[test_case::test_case("0.165.0-alpha.1", true; "next_minor_prerelease")]
#[test_case::test_case("", false; "missing")]
#[test_case::test_case("invalid", false; "malformed")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discovery_checks_version_and_retries_disconnect(
    version: &'static str,
    supported: bool,
) -> anyhow::Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("ws://{}", listener.local_addr()?);
    let attempts = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&attempts);
    let _server = AbortOnDropHandle::new(tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let mut socket = accept_async(stream).await?;
            while let Some(message) = socket.next().await {
                let Message::Text(text) = message? else {
                    continue;
                };
                let request: serde_json::Value = serde_json::from_str(text.as_ref())?;
                if request.get("id").is_none() {
                    continue;
                }
                let mut info = json!({
                    "shell":{"name":"bash","path":"/bin/bash"},
                    "capabilities":{"capabilityDiscoveryV2":true}
                });
                if !version.is_empty() {
                    info["executorVersion"] = json!(version);
                }
                let result = match request["method"].as_str() {
                    Some("initialize") => {
                        // V2 support is advertised by the executor, not negotiated by the client.
                        assert!(request["params"].get("capabilityDiscoveryV2").is_none());
                        json!({"sessionId":"discovery-recovery", "environmentInfo":info})
                    }
                    Some("environment/info") => info,
                    Some(CAPABILITIES_DISCOVER_V2_METHOD) => {
                        let first = {
                            let mut attempts = recorded.lock().await;
                            attempts.push(request["params"].clone());
                            attempts.len() == 1
                        };
                        if first {
                            break;
                        }
                        serde_json::to_value(DiscoverV2CapabilitiesResponse::default())?
                    }
                    method => anyhow::bail!("unexpected executor method: {method:?}"),
                };
                socket
                    .send(Message::Text(
                        json!({"id":request["id"],"result":result})
                            .to_string()
                            .into(),
                    ))
                    .await?;
            }
        }
        anyhow::Ok(())
    }));
    let environment = Environment::remote_with_transport(
        ExecServerTransportParams::websocket_url(url, Duration::from_secs(5)),
        /*local_runtime_paths*/ None,
        HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
        ScopedSkillsConfig::default(),
    );
    // DiscoveryV2 alone never grants permission to materialize bundles.
    assert!(matches!(environment.reconcile_plugins().await,
        Err(crate::ExecServerError::Protocol(message)) if message.contains("does not support plugin/reconcile")
    ));
    let params = DiscoverV2CapabilitiesRequest {
        force_reload: false,
        cwd: PathUri::parse("file:///caller/project-b")?,
        sandbox: None,
    };
    let response = tokio::time::timeout(
        Duration::from_secs(12),
        environment.discover_capabilities_v2(params.clone()),
    )
    .await?;
    if !supported {
        assert!(
            matches!(&response, Err(crate::ExecServerError::Protocol(message))
                if message == "capabilities/discoverV2 is unavailable in this environment session"),
            "unexpected discovery response: {response:?}"
        );
        assert_eq!(*attempts.lock().await, Vec::<serde_json::Value>::new());
        return Ok(());
    }
    assert_eq!(response?, DiscoverV2CapabilitiesResponse::default());
    let mut sandbox = crate::FileSystemSandboxContext::from_permission_profile(
        codex_protocol::models::PermissionProfile::read_only(),
        params.cwd.clone(),
    );
    sandbox.windows_sandbox_selection = crate::WindowsSandboxSelection::Mxc;
    let error = environment
        .discover_capabilities_v2(DiscoverV2CapabilitiesRequest {
            sandbox: Some(sandbox),
            ..params.clone()
        })
        .await
        .expect_err("MXC must not be sent to an executor that cannot enforce it");
    assert!(
        error
            .to_string()
            .contains("does not support the requested MXC Windows sandbox")
    );
    assert_eq!(
        *attempts.lock().await,
        vec![
            serde_json::to_value(&params)?,
            serde_json::to_value(&params)?
        ]
    );
    Ok(())
}

struct ReconcileExecutor {
    environment: Arc<Environment>,
    request: DiscoverV2CapabilitiesRequest,
    inventory: tokio::sync::watch::Sender<serde_json::Value>,
    calls: tokio::sync::mpsc::UnboundedReceiver<&'static str>,
    reply: tokio::sync::mpsc::UnboundedSender<serde_json::Value>,
    _server: AbortOnDropHandle<anyhow::Result<()>>,
}

fn slack_inventory() -> serde_json::Value {
    json!({
        "plugins":[{
            "id":"slack@cloud", "displayName":"Slack", "remotePluginId":"slack",
            "version":"1", "root":"file:///slack", "skills":[],
            "files":{"manifest":{"path":"file:///slack/.codex-plugin/plugin.json",
                "contents":"{\"name\":\"slack\"}"}}
        }],
        "skills":[]
    })
}

async fn reconcile_executor() -> anyhow::Result<ReconcileExecutor> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("ws://{}", listener.local_addr()?);
    let (inventory, current) = tokio::sync::watch::channel(json!({"plugins":[], "skills":[]}));
    let (send, calls) = tokio::sync::mpsc::unbounded_channel();
    let (reply, mut replies) = tokio::sync::mpsc::unbounded_channel();
    let _server = AbortOnDropHandle::new(tokio::spawn(async move {
        let mut socket = accept_async(listener.accept().await?.0).await?;
        let mut cached_inventory = None;
        while let Some(message) = socket.next().await {
            let Message::Text(text) = message? else {
                continue;
            };
            let request: serde_json::Value = serde_json::from_str(text.as_ref())?;
            if request.get("id").is_none() {
                continue;
            }
            let info = json!({
                "shell":{"name":"bash","path":"/bin/bash"},
                "executorVersion":"0.164.0",
                "capabilities":{"capabilityDiscoveryV2":true, "pluginReconcile":true}
            });
            let result = match request["method"].as_str() {
                Some("initialize") => json!({"sessionId":"work", "environmentInfo":info}),
                Some("environment/info") => info,
                Some(PLUGIN_RECONCILE_METHOD) => {
                    send.send(PLUGIN_RECONCILE_METHOD)?;
                    replies.recv().await.expect("test supplies a reply")
                }
                Some(CAPABILITIES_DISCOVER_V2_METHOD) => {
                    send.send(CAPABILITIES_DISCOVER_V2_METHOD)?;
                    if request["params"]["forceReload"] == true {
                        cached_inventory = None;
                    }
                    cached_inventory
                        .get_or_insert_with(|| current.borrow().clone())
                        .clone()
                }
                method => anyhow::bail!("unexpected executor method: {method:?}"),
            };
            socket
                .send(Message::Text(
                    json!({"id":request["id"],"result":result})
                        .to_string()
                        .into(),
                ))
                .await?;
        }
        anyhow::Ok(())
    }));
    let environment = Arc::new(Environment::remote_with_transport(
        ExecServerTransportParams::websocket_url(url, Duration::from_secs(5)),
        /*local_runtime_paths*/ None,
        HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
        ScopedSkillsConfig::default(),
    ));
    let request = DiscoverV2CapabilitiesRequest {
        force_reload: false,
        cwd: PathUri::parse("file:///project")?,
        sandbox: None,
    };
    Ok(ReconcileExecutor {
        environment,
        request,
        inventory,
        calls,
        reply,
        _server,
    })
}

#[tokio::test]
async fn first_partial_reply_after_timeout_refreshes_once_and_keeps_backoff() -> anyhow::Result<()>
{
    let ReconcileExecutor {
        environment,
        request,
        inventory,
        mut calls,
        reply,
        _server,
    } = reconcile_executor().await?;
    let cache = crate::ExecutorCapabilityDiscoveryV2Cache::default();
    let read =
        |mode| cache.discover_with_reconciliation("executor", &environment, request.clone(), mode);
    reply.send(json!({"changed":false, "failedRemotePluginIds":[]}))?;
    let before = read(Blocking).await?;
    assert_eq!(calls.try_recv()?, PLUGIN_RECONCILE_METHOD);
    assert_eq!(calls.try_recv()?, CAPABILITIES_DISCOVER_V2_METHOD);

    // Slack is installed, but the reply arrives after the caller times out.
    cache.invalidate_plugins(/*session*/ None);
    inventory.send_replace(slack_inventory());
    assert!(Arc::ptr_eq(&before, &read(Background).await?));
    assert_eq!(calls.recv().await, Some(PLUGIN_RECONCILE_METHOD));
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(4)).await;
    assert!(Arc::ptr_eq(&before, &read(Blocking).await?));
    tokio::time::resume();
    reply.send(json!({"changed":true, "failedRemotePluginIds":[]}))?;
    assert!(Arc::ptr_eq(&before, &read(Blocking).await?));
    assert!(calls.try_recv().is_err());

    // The automatic retry reveals Slack even though Linear still fails.
    let partial = json!({"changed":false, "failedRemotePluginIds":["linear"]});
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(1)).await;
    tokio::time::resume();
    reply.send(partial.clone())?;
    let after = read(Blocking).await?;
    assert_eq!(
        *after,
        serde_json::from_value::<DiscoverV2CapabilitiesResponse>(slack_inventory())?
    );
    assert_eq!(calls.try_recv()?, PLUGIN_RECONCILE_METHOD);
    assert_eq!(calls.try_recv()?, CAPABILITIES_DISCOVER_V2_METHOD);

    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(1)).await;
    assert!(Arc::ptr_eq(&after, &read(Blocking).await?));
    assert!(calls.try_recv().is_err());
    tokio::time::advance(Duration::from_secs(1)).await;
    tokio::time::resume();
    reply.send(partial)?;
    assert!(Arc::ptr_eq(&after, &read(Blocking).await?));
    assert_eq!(calls.try_recv()?, PLUGIN_RECONCILE_METHOD);
    assert!(calls.try_recv().is_err());
    Ok(())
}

#[tokio::test]
async fn queued_plugin_refresh_reloads_after_an_unchanged_partial_reply() -> anyhow::Result<()> {
    let ReconcileExecutor {
        environment,
        request,
        inventory,
        mut calls,
        reply,
        _server,
    } = reconcile_executor().await?;
    let cache = crate::ExecutorCapabilityDiscoveryV2Cache::default();
    let read =
        |mode| cache.discover_with_reconciliation("executor", &environment, request.clone(), mode);
    let before = read(Disabled).await?;
    assert_eq!(calls.try_recv()?, CAPABILITIES_DISCOVER_V2_METHOD);
    assert!(Arc::ptr_eq(&before, &read(Background).await?));
    assert_eq!(calls.recv().await, Some(PLUGIN_RECONCILE_METHOD));

    cache.invalidate_plugins(/*session*/ None);
    reply.send(json!({"changed":false, "failedRemotePluginIds":[]}))?;
    let (after, follow_up) = tokio::join!(read(Blocking), async {
        assert_eq!(calls.recv().await, Some(PLUGIN_RECONCILE_METHOD));
        assert!(Arc::ptr_eq(&before, &read(Disabled).await?));
        inventory.send_replace(slack_inventory());
        reply.send(json!({"changed":false, "failedRemotePluginIds":["linear"]}))?;
        anyhow::Ok(())
    });
    follow_up?;
    assert_eq!(
        *after?,
        serde_json::from_value::<DiscoverV2CapabilitiesResponse>(slack_inventory())?
    );
    assert_eq!(calls.try_recv()?, CAPABILITIES_DISCOVER_V2_METHOD);
    assert!(calls.try_recv().is_err());
    Ok(())
}

#[tokio::test]
async fn prewarm_waits_but_step_retries_and_refreshes_keep_serving_discovery() -> anyhow::Result<()>
{
    use codex_otel::MetricsConfig;
    use codex_otel::SessionTelemetry;
    use codex_protocol::ThreadId;
    use codex_protocol::protocol::SessionSource;
    use opentelemetry_sdk::metrics::InMemoryMetricExporter;
    use opentelemetry_sdk::metrics::data::AggregatedMetrics;
    use opentelemetry_sdk::metrics::data::MetricData;

    let ReconcileExecutor {
        environment,
        request: a,
        inventory,
        mut calls,
        reply,
        _server,
    } = reconcile_executor().await?;
    let telemetry = SessionTelemetry::new(
        ThreadId::new(),
        "test",
        "test",
        /*account_id*/ None,
        /*account_email*/ None,
        /*auth_mode*/ None,
        "test".to_string(),
        /*log_user_prompts*/ false,
        "tty".to_string(),
        SessionSource::Exec,
    )
    .with_metrics_config(
        MetricsConfig::in_memory("test", "test", "1", InMemoryMetricExporter::default())
            .with_runtime_reader(),
    )?;
    let cache = crate::ExecutorCapabilityDiscoveryV2Cache::with_telemetry(telemetry.clone());
    let discover =
        |request, mode| cache.discover_with_reconciliation("executor", &environment, request, mode);
    let b = DiscoverV2CapabilitiesRequest {
        cwd: PathUri::parse("file:///project-b")?,
        ..a.clone()
    };
    let reconcile = PLUGIN_RECONCILE_METHOD;
    let read = CAPABILITIES_DISCOVER_V2_METHOD;
    discover(a.clone(), Disabled).await?;
    assert_eq!(calls.try_recv()?, read);
    cache.invalidate_plugins(/*session*/ None);
    discover(a.clone(), Disabled).await?;
    assert_eq!(calls.try_recv()?, read);

    // A partial change refreshes the warm project and shares one cooldown with the cold one.
    reply.send(json!({"changed":true, "failedRemotePluginIds":["linear"]}))?;
    let first_a = discover(a.clone(), Blocking).await?;
    let first_b = discover(b.clone(), Background).await?;
    assert_eq!(
        [calls.try_recv()?, calls.try_recv()?, calls.try_recv()?],
        [reconcile, read, read]
    );
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(1)).await;
    tokio::time::resume();

    // Hold the retry open. Neither project waits or starts a second pass.
    let cached = discover(a.clone(), Background).await?;
    assert!(Arc::ptr_eq(&first_a, &cached));
    assert_eq!(calls.recv().await, Some(reconcile));
    let cached = discover(b.clone(), Background).await?;
    assert!(Arc::ptr_eq(&first_b, &cached));
    // An invalid response leaves both cached inventories intact.
    reply.send(json!({}))?;
    assert!(Arc::ptr_eq(&first_a, &discover(a.clone(), Blocking).await?));
    assert!(Arc::ptr_eq(
        &first_b,
        &discover(b.clone(), Background).await?
    ));
    assert!(calls.try_recv().is_err());

    // An explicit refresh bypasses backoff and reloads both projects after the lost reply.
    cache.invalidate_plugins(/*session*/ None);
    reply.send(json!({"changed":false, "failedRemotePluginIds":[]}))?;
    discover(a.clone(), Blocking).await?;
    discover(b, Background).await?;
    assert_eq!(
        [calls.try_recv()?, calls.try_recv()?, calls.try_recv()?],
        [reconcile, read, read]
    );

    cache.invalidate_discovery(/*session*/ None);
    let after_skills = discover(a.clone(), Background).await?;
    assert_eq!(calls.try_recv()?, read);

    // Another thread installed Slack.
    inventory.send_replace(slack_inventory());
    cache.invalidate_plugins(/*session*/ None);
    let cached = discover(a.clone(), Background).await?;
    assert!(Arc::ptr_eq(&after_skills, &cached));
    assert_eq!(calls.recv().await, Some(reconcile));
    reply.send(json!({"changed":false, "failedRemotePluginIds":[]}))?;
    let refreshed = discover(a.clone(), Blocking).await?;
    assert_eq!(
        *refreshed,
        serde_json::from_value::<DiscoverV2CapabilitiesResponse>(slack_inventory())?
    );
    assert_eq!(calls.try_recv()?, read);
    assert!(Arc::ptr_eq(&refreshed, &discover(a, Background).await?));
    assert!(calls.try_recv().is_err());

    // Shared, disabled and cached lookups did not add attempts.
    let snapshot = telemetry.snapshot_metrics()?;
    let metric = snapshot
        .scope_metrics()
        .flat_map(opentelemetry_sdk::metrics::data::ScopeMetrics::metrics)
        .find(|metric| metric.name() == "codex.plugins.executor.reconcile.result")
        .expect("reconciliation counter");
    let AggregatedMetrics::U64(MetricData::Sum(sum)) = metric.data() else {
        panic!("expected a counter");
    };
    let mut outcomes = sum
        .data_points()
        .map(|point| {
            let outcome = point
                .attributes()
                .find(|tag| tag.key.as_str() == "outcome")
                .expect("outcome tag");
            (outcome.value.to_string(), point.value())
        })
        .collect::<Vec<_>>();
    outcomes.sort();
    assert_eq!(
        outcomes,
        [
            ("complete".into(), 2),
            ("failure".into(), 1),
            ("partial".into(), 1)
        ]
    );
    Ok(())
}
