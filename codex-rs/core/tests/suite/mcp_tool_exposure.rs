use anyhow::Result;
use codex_config::Constrained;
use codex_core::CloudCatalogRefreshPolicy;
use codex_core::CodexThread;
use codex_core::EnvironmentConfig;
use codex_core::TurnInputRequest;
use codex_core::TurnStartOptions;
use codex_core::config::Config;
use codex_core::windows_sandbox::WindowsSandboxLevelExt;
use codex_extension_api::CloudCatalogRefreshOutcome;
use codex_extension_api::ExtensionFuture;
use codex_extension_api::ExtensionRegistryBuilder;
use codex_extension_api::McpServerContribution;
use codex_extension_api::McpServerContributionContext;
use codex_extension_api::McpServerContributor;
use codex_extension_api::ThreadLifecycleContributor;
use codex_extension_api::ThreadStartInput;
use codex_features::Feature;
use codex_history::RolloutItem;
use codex_mcp::CODEX_APPS_MCP_SERVER_NAME;
use codex_mcp::CodexAppsResourceListParams;
use codex_mcp::McpResourceClient;
use codex_mcp::McpSnapshotDetail;
use codex_protocol::capabilities::CapabilityRootLocation;
use codex_protocol::capabilities::SelectedCapabilityRoot;
use codex_protocol::config_types::WindowsSandboxLevel;
use codex_protocol::models::PermissionProfile;
use codex_protocol::models::PermissionProfileSnapshot;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use codex_protocol::request_user_input::RequestUserInputAnswer;
use codex_protocol::request_user_input::RequestUserInputResponse;
use codex_protocol::user_input::UserInput;
use core_test_support::AnswerPrompt;
use core_test_support::apps_test_server::AppsTestServer;
use core_test_support::apps_test_server::SEARCH_CALENDAR_CREATE_TOOL;
use core_test_support::apps_test_server::SEARCH_CALENDAR_NAMESPACE;
use core_test_support::apps_test_server::search_capable_apps_builder;
use core_test_support::context_snapshot;
use core_test_support::context_snapshot::ContextSnapshotOptions;
use core_test_support::context_snapshot::SnapshotEntry;
use core_test_support::responses;
use core_test_support::responses::ResponsesRequest;
use core_test_support::responses::ev_assistant_message;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_custom_tool_call;
use core_test_support::responses::ev_function_call;
use core_test_support::responses::ev_function_call_with_namespace;
use core_test_support::responses::ev_response_created;
use core_test_support::responses::mount_sse_once_match;
use core_test_support::responses::mount_sse_sequence;
use core_test_support::responses::namespace_child_tool;
use core_test_support::responses::sse;
use core_test_support::skip_if_no_network;
use core_test_support::wait_for_event;
use core_test_support::wait_for_mcp_server;
use pretty_assertions::assert_eq;
use rmcp::model::ReadResourceRequestParams;
use serde::Deserialize;
use serde_json::Value;
use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::Weak;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tempfile::TempDir;
use tokio::sync::Semaphore;
use tracing::Subscriber;
use tracing::span::Attributes;
use tracing::span::Id;
use tracing_subscriber::Layer;
use tracing_subscriber::layer::Context as LayerContext;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use wiremock::Mock;
use wiremock::Request;
use wiremock::ResponseTemplate;
use wiremock::matchers::body_partial_json;
use wiremock::matchers::method;
use wiremock::matchers::path_regex;

#[derive(Clone, Default)]
struct McpCacheCounters {
    binding_captures: Arc<AtomicUsize>,
    search_handler_constructions: Arc<AtomicUsize>,
}

impl<S: Subscriber> Layer<S> for McpCacheCounters {
    fn on_new_span(&self, attributes: &Attributes<'_>, _id: &Id, _context: LayerContext<'_, S>) {
        let metadata = attributes.metadata();
        match (metadata.target(), metadata.name()) {
            ("codex_mcp::connection_manager::tool_catalog", "capture_binding_with_metadata") => {
                self.binding_captures.fetch_add(1, Ordering::SeqCst);
            }
            ("codex_core::tools::handlers::tool_search", "new") => {
                self.search_handler_constructions
                    .fetch_add(1, Ordering::SeqCst);
            }
            _ => {}
        }
    }
}

struct McpResourceClientCapture {
    client: Arc<Mutex<Option<McpResourceClient>>>,
}

struct CoalescingMcpContributor {
    block_next: AtomicBool,
    entered: Semaphore,
    release: Semaphore,
    observed_markers: Mutex<Vec<String>>,
    contributions: Mutex<Vec<McpServerContribution>>,
    discovery_thread: Mutex<Option<Weak<CodexThread>>>,
    saw_turn_started: AtomicBool,
}

struct AppsMcpServerContributor {
    id: &'static str,
    url: String,
    root_resolved: Option<Arc<Semaphore>>,
}

struct SessionSourceMcpContributor {
    observed_sources: Arc<Mutex<Vec<SessionSource>>>,
}

impl CoalescingMcpContributor {
    fn new() -> Self {
        Self {
            block_next: AtomicBool::new(false),
            entered: Semaphore::new(0),
            release: Semaphore::new(0),
            observed_markers: Mutex::new(Vec::new()),
            contributions: Mutex::new(Vec::new()),
            discovery_thread: Mutex::new(None),
            saw_turn_started: AtomicBool::new(false),
        }
    }
}

impl McpServerContributor<Config> for CoalescingMcpContributor {
    fn id(&self) -> &'static str {
        "coalescing_mcp_refresh_test"
    }

    fn contribute<'a>(
        &'a self,
        context: McpServerContributionContext<'a, Config>,
    ) -> ExtensionFuture<'a, Vec<McpServerContribution>> {
        Box::pin(async move {
            let marker = context
                .config()
                .mcp_servers
                .get()
                .keys()
                .next()
                .cloned()
                .unwrap_or_else(|| "initial".to_string());
            self.observed_markers
                .lock()
                .expect("observed markers lock should not be poisoned")
                .push(marker.clone());
            let discovery_thread = self
                .discovery_thread
                .lock()
                .expect("discovery thread lock should not be poisoned")
                .take();
            if let Some(thread) = discovery_thread.and_then(|thread| thread.upgrade()) {
                // The test transfers its sole event reader here until discovery is released.
                // Snapshot the queue so a later TurnStarted cannot satisfy the ordering check.
                for _ in 0..thread.queued_event_count() {
                    let event = thread
                        .next_event()
                        .await
                        .expect("thread should remain open");
                    if matches!(event.msg, EventMsg::TurnStarted(_)) {
                        self.saw_turn_started.store(true, Ordering::SeqCst);
                    }
                }
            }
            let block_next = self.block_next.swap(false, Ordering::SeqCst);
            if marker != "initial" || block_next {
                self.entered.add_permits(1);
            }
            if block_next {
                self.release
                    .acquire()
                    .await
                    .expect("release semaphore should remain open")
                    .forget();
            }
            self.contributions
                .lock()
                .expect("contributions lock should not be poisoned")
                .clone()
        })
    }
}

impl McpServerContributor<Config> for AppsMcpServerContributor {
    fn id(&self) -> &'static str {
        self.id
    }

    fn contribute<'a>(
        &'a self,
        context: McpServerContributionContext<'a, Config>,
    ) -> ExtensionFuture<'a, Vec<McpServerContribution>> {
        Box::pin(async move {
            if context
                .ready_selected_capability_roots()
                .is_some_and(|roots| !roots.is_empty())
                && let Some(root_resolved) = &self.root_resolved
            {
                root_resolved.add_permits(1);
            }
            let config = Box::new(
                serde_json::from_value(json!({ "url": self.url }))
                    .expect("test Apps MCP server config should be valid"),
            );
            let contribution = if self.id == "hosted_plugin_runtime" {
                McpServerContribution::HostedApps {
                    config,
                    protocol_mode: None,
                    request_hook: None,
                    auth_provider: None,
                }
            } else {
                McpServerContribution::set(CODEX_APPS_MCP_SERVER_NAME.to_string(), config)
            };
            vec![contribution]
        })
    }
}

impl McpServerContributor<Config> for SessionSourceMcpContributor {
    fn id(&self) -> &'static str {
        "session_source_mcp_test"
    }

    fn contribute<'a>(
        &'a self,
        context: McpServerContributionContext<'a, Config>,
    ) -> ExtensionFuture<'a, Vec<McpServerContribution>> {
        Box::pin(async move {
            self.observed_sources
                .lock()
                .expect("observed sources lock should not be poisoned")
                .push(
                    context
                        .session_source()
                        .expect("thread-scoped MCP resolution should identify its session source")
                        .clone(),
                );
            Vec::new()
        })
    }
}

fn format_labeled_requests_snapshot(
    scenario: &str,
    sections: &[(&str, &ResponsesRequest)],
) -> String {
    context_snapshot::format_labeled_requests_snapshot(
        scenario,
        sections,
        &ContextSnapshotOptions::default().rewrite_known_segments(),
    )
}

fn configure_mcp_only_deferred_tools(config: &mut Config) {
    config.experimental_request_user_input_enabled = false;
    config.update_plan_enabled = true;
    config.agents_enabled = false;
}

fn tools_state_sections(request: &ResponsesRequest) -> Vec<String> {
    request
        .message_input_texts("developer")
        .into_iter()
        .filter(|text| text.starts_with("<tools>"))
        .collect()
}

fn completed_response_sequence(count: usize) -> Vec<String> {
    (1..=count)
        .map(|index| {
            sse(vec![
                ev_response_created(&format!("resp-{index}")),
                ev_assistant_message(&format!("msg-{index}"), "done"),
                ev_completed(&format!("resp-{index}")),
            ])
        })
        .collect()
}

impl ThreadLifecycleContributor<Config> for McpResourceClientCapture {
    fn on_thread_start<'a>(
        &'a self,
        input: ThreadStartInput<'a, Config>,
    ) -> ExtensionFuture<'a, ()> {
        Box::pin(async move {
            let client = input
                .mcp_resource_client
                .as_ref()
                .expect("host should supply an MCP resource client");
            *self
                .client
                .lock()
                .expect("capture lock should not be poisoned") = Some(client.as_ref().clone());
        })
    }
}

fn config_with_mcp_marker(base: &Config, marker: &str) -> Config {
    let mut config = base.clone();
    let server = serde_json::from_value(json!({
        "url": "http://127.0.0.1:1/mcp",
        "enabled": false,
    }))
    .expect("test MCP server config");
    config
        .mcp_servers
        .set(HashMap::from([(marker.to_string(), server)]))
        .expect("test config should allow MCP servers");
    config
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn root_and_spawned_subagent_receive_distinct_mcp_session_sources() -> Result<()> {
    skip_if_no_network!(Ok(()));

    const PARENT_PROMPT: &str = "spawn an agent to verify its MCP session source";
    const CHILD_PROMPT: &str = "child: report that MCP configuration completed";
    const SPAWN_CALL_ID: &str = "mcp-session-source-spawn";

    let server = responses::start_mock_server().await;
    let spawn_args = serde_json::to_string(&json!({ "message": CHILD_PROMPT }))?;
    mount_sse_once_match(
        &server,
        |request: &Request| {
            std::str::from_utf8(&request.body).is_ok_and(|body| body.contains(PARENT_PROMPT))
                && !request.headers.contains_key("x-openai-subagent")
        },
        sse(vec![
            ev_response_created("resp-parent-spawn"),
            ev_function_call_with_namespace(
                SPAWN_CALL_ID,
                "multi_agent_v1",
                "spawn_agent",
                &spawn_args,
            ),
            ev_completed("resp-parent-spawn"),
        ]),
    )
    .await;
    let child_response = mount_sse_once_match(
        &server,
        |request: &Request| {
            std::str::from_utf8(&request.body).is_ok_and(|body| body.contains(CHILD_PROMPT))
                && request
                    .headers
                    .get("x-openai-subagent")
                    .and_then(|value| value.to_str().ok())
                    == Some("collab_spawn")
        },
        sse(vec![
            ev_response_created("resp-child"),
            ev_assistant_message("msg-child", "child done"),
            ev_completed("resp-child"),
        ]),
    )
    .await;
    mount_sse_once_match(
        &server,
        |request: &Request| {
            std::str::from_utf8(&request.body).is_ok_and(|body| body.contains(SPAWN_CALL_ID))
                && !request.headers.contains_key("x-openai-subagent")
        },
        sse(vec![
            ev_response_created("resp-parent-complete"),
            ev_assistant_message("msg-parent", "parent done"),
            ev_completed("resp-parent-complete"),
        ]),
    )
    .await;

    let observed_sources = Arc::new(Mutex::new(Vec::new()));
    let mut extensions = ExtensionRegistryBuilder::<Config>::new();
    extensions.mcp_server_contributor(Arc::new(SessionSourceMcpContributor {
        observed_sources: observed_sources.clone(),
    }));
    let test = core_test_support::test_codex::test_codex()
        .with_extensions(Arc::new(extensions.build()))
        .build(&server)
        .await?;

    test.submit_turn(PARENT_PROMPT).await?;
    tokio::time::timeout(Duration::from_secs(/*secs*/ 10), async {
        while child_response.requests().is_empty() {
            tokio::time::sleep(Duration::from_millis(/*millis*/ 10)).await;
        }
    })
    .await?;

    let observed_sources = observed_sources
        .lock()
        .expect("observed sources lock should not be poisoned");
    assert!(observed_sources.contains(&SessionSource::Exec));
    assert!(observed_sources.iter().any(|source| matches!(
        source,
        SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
            parent_thread_id,
            ..
        }) if *parent_thread_id == test.session_configured.thread_id
    )));

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_turn_reuses_local_and_cloud_servers_after_cancelled_refresh() -> Result<()> {
    skip_if_no_network!(Ok(()));
    core_test_support::skip_if_wine_exec!(Ok(()), "requires a Windows test_stdio_server");

    let fixture = CloudRefreshFixture::new(/*other_server*/ None).await?;
    let release_startup = fixture.startup.hold_next_successful_initialize();
    // Drop the refresh at the caller's deadline with the cloud handshake still in flight.
    tokio::select! {
        result = fixture.test.codex.refresh_cloud_plugins(CloudCatalogRefreshPolicy::Standard) => panic!("expected pending catalog: {result:?}"),
        started = tokio::time::timeout(Duration::from_secs(5), async {
            while fixture.startup.initialize_attempts() == 0 {
                tokio::task::yield_now().await;
            }
        }) => started.expect("cloud startup should begin while the other lookup is pending"),
    }
    release_startup.send(())?;
    fixture.assert_first_turn_uses_both_tools().await?;
    fixture.assert_start_counts(/*cloud_attempts*/ 1).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_turn_recovers_server_that_failed_during_cloud_refresh() -> Result<()> {
    skip_if_no_network!(Ok(()));
    core_test_support::skip_if_wine_exec!(Ok(()), "requires a Windows test_stdio_server");

    // A configured server has already failed when the plugin adds the calendar.
    let other = responses::start_mock_server().await;
    let (apps, broken) = AppsTestServer::mount_with_startup_control(&other).await?;
    broken.fail_next_initialize_attempts(usize::MAX);
    let fixture = CloudRefreshFixture::new(Some(apps)).await?;
    assert_eq!(broken.initialize_attempts(), 1);
    fixture
        .refresh_with_startup_failures(/*failures*/ 1)
        .await?;
    fixture.assert_first_turn_uses_both_tools().await?;
    fixture.assert_start_counts(/*cloud_attempts*/ 2).await?;
    // Each publication may retry the configured server: initial, plugin update, recovery.
    assert!((2..=3).contains(&broken.initialize_attempts()));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cloud_refresh_retries_persistent_startup_failure_only_once() -> Result<()> {
    skip_if_no_network!(Ok(()));
    core_test_support::skip_if_wine_exec!(Ok(()), "requires a Windows test_stdio_server");

    let fixture = CloudRefreshFixture::new(/*other_server*/ None).await?;
    fixture.refresh_with_startup_failures(usize::MAX).await?;
    wait_for_calendar_failure(&fixture.test.codex).await;
    for prompt in ["first message", "follow-up"] {
        let response = responses::mount_sse_once(
            &fixture.server,
            sse(vec![
                ev_response_created("resp-1"),
                ev_assistant_message("msg-1", "done"),
                ev_completed("resp-1"),
            ]),
        )
        .await;
        fixture.test.submit_text_turn(prompt).await?;
        let body = response.single_request().body_json();
        assert!(namespace_child_tool(&body, "mcp__calendar", "calendar_list_events").is_none());
        assert!(namespace_child_tool(&body, "mcp__local", "echo").is_some());
    }
    fixture.assert_start_counts(/*cloud_attempts*/ 2).await
}

#[derive(Default)]
struct PendingCatalog {
    entered: tokio::sync::Notify,
    finish: tokio::sync::Notify,
}

impl codex_extension_api::TurnLifecycleContributor for PendingCatalog {
    fn refresh_cloud_catalog<'a>(
        &'a self,
        _input: codex_extension_api::CloudCatalogRefreshInput<'a>,
    ) -> ExtensionFuture<'a, CloudCatalogRefreshOutcome> {
        Box::pin(async move {
            self.entered.notify_one();
            self.finish.notified().await;
            CloudCatalogRefreshOutcome::UNCHANGED
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_turn_recovers_configured_server_with_plugins_disabled() -> Result<()> {
    check_configured_server_recovery(/*cancel*/ false).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_turn_recovers_configured_server_after_cancelled_discovery() -> Result<()> {
    check_configured_server_recovery(/*cancel*/ true).await
}

async fn check_configured_server_recovery(cancel: bool) -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = responses::start_mock_server().await;
    let (apps, startup) = AppsTestServer::mount_with_startup_control(&server).await?;
    let fail_startup = startup.hold_initialize_until_failure();
    let calendar = serde_json::from_value(json!({
        "url": format!("{}/api/codex/ps/mcp", apps.chatgpt_base_url),
    }))?;
    let skills = Arc::new(PendingCatalog::default());
    let mut extensions = ExtensionRegistryBuilder::<Config>::new();
    extensions.turn_lifecycle_contributor(skills.clone());
    let test = core_test_support::test_codex::test_codex()
        .with_extensions(Arc::new(extensions.build()))
        .with_config(move |config| {
            config
                .features
                .disable(Feature::Plugins)
                .expect("test config should allow disabling plugins");
            config
                .mcp_servers
                .set(HashMap::from([("calendar".to_string(), calendar)]))
                .expect("test config should accept MCP servers");
            config
                .features
                .enable(Feature::CodeModeOnly)
                .expect("test config should allow code mode");
            config.code_mode.direct_only_tool_namespaces = vec!["mcp__calendar".to_string()];
        })
        .build(&server)
        .await?;
    let mut refresh = Box::pin(
        test.codex
            .refresh_cloud_plugins(CloudCatalogRefreshPolicy::Standard),
    );
    tokio::select! {
        result = &mut refresh => panic!("expected pending skills: {result:?}"),
        _ = skills.entered.notified() => {}
    }
    fail_startup.send(())?;
    wait_for_calendar_failure(&test.codex).await;
    assert_eq!(startup.initialize_attempts(), 1);
    if cancel {
        drop(refresh);
    } else {
        skills.finish.notify_one();
        refresh.await?;
    }

    let response = responses::mount_sse_once(
        &server,
        sse(vec![
            ev_response_created("resp-1"),
            ev_assistant_message("msg-1", "done"),
            ev_completed("resp-1"),
        ]),
    )
    .await;
    test.submit_text_turn("list calendar events").await?;
    let body = response.single_request().body_json();
    assert_eq!(startup.initialize_attempts(), 2);
    assert!(namespace_child_tool(&body, "mcp__calendar", "calendar_list_events").is_some());
    test.codex.shutdown_and_wait().await?;
    Ok(())
}

async fn wait_for_calendar_failure(codex: &CodexThread) {
    wait_for_event(codex, |event| matches!(event,
        EventMsg::McpStartupUpdate(update) if update.server == "calendar"
            && matches!(update.status, codex_protocol::protocol::McpStartupStatus::Failed { .. })
    )).await;
}

struct CloudRefreshFixture {
    test: core_test_support::test_codex::TestCodex,
    server: wiremock::MockServer,
    startup: core_test_support::apps_test_server::AppsTestServerStartupControl,
    skills: Arc<PendingCatalog>,
    dir: TempDir,
}

impl CloudRefreshFixture {
    async fn new(other_server: Option<AppsTestServer>) -> Result<Self> {
        let dir = TempDir::new()?;
        let starts = dir.path().join("local-process-starts");
        let local_config = serde_json::from_value(json!({
            "command": core_test_support::stdio_server_bin()?,
            "env": {"MCP_TEST_PROCESS_START_LOG": starts},
            "enabled_tools": ["echo"],
            "default_tools_approval_mode": "approve",
        }))?;

        struct PublishServer {
            contributor: Arc<CoalescingMcpContributor>,
            server: McpServerContribution,
        }
        impl codex_extension_api::TurnLifecycleContributor for PublishServer {
            fn refresh_cloud_catalog<'a>(
                &'a self,
                _input: codex_extension_api::CloudCatalogRefreshInput<'a>,
            ) -> ExtensionFuture<'a, CloudCatalogRefreshOutcome> {
                Box::pin(async move {
                    *self
                        .contributor
                        .contributions
                        .lock()
                        .expect("test contributions lock should not be poisoned") =
                        vec![self.server.clone()];
                    CloudCatalogRefreshOutcome {
                        result: Ok(()),
                        needs_mcp_refresh: true,
                    }
                })
            }
        }
        let server = responses::start_mock_server().await;
        let (apps, startup) = AppsTestServer::mount_with_startup_control(&server).await?;
        let contributor = Arc::new(CoalescingMcpContributor::new());
        let mut extensions = ExtensionRegistryBuilder::<Config>::new();
        extensions.mcp_server_contributor(contributor.clone());
        extensions.turn_lifecycle_contributor(Arc::new(PublishServer {
            contributor,
            server: McpServerContribution::set(
                "calendar".to_string(),
                Box::new(serde_json::from_value(json!({
                    "url": format!("{}/api/codex/ps/mcp", apps.chatgpt_base_url),
                    "default_tools_approval_mode": "approve",
                }))?),
            ),
        }));
        let skills = Arc::new(PendingCatalog::default());
        extensions.turn_lifecycle_contributor(skills.clone());
        let mut configured = HashMap::from([("local".to_string(), local_config)]);
        if let Some(other) = other_server {
            configured.insert(
                "broken".to_string(),
                serde_json::from_value(json!({
                    "url": format!("{}/api/codex/ps/mcp", other.chatgpt_base_url),
                }))?,
            );
        }
        let test = core_test_support::test_codex::test_codex()
            .with_extensions(Arc::new(extensions.build()))
            .with_config(move |config| {
                config
                    .mcp_servers
                    .set(configured)
                    .expect("test config should accept MCP servers");
                config
                    .features
                    .enable(Feature::CodeModeOnly)
                    .expect("test config should allow code mode");
                config.code_mode.direct_only_tool_namespaces =
                    vec!["mcp__calendar".to_string(), "mcp__local".to_string()];
            })
            .build(&server)
            .await?;
        wait_for_mcp_server(&test.codex, "local").await?;
        assert_eq!(std::fs::read_to_string(starts)?.lines().count(), 1);
        Ok(Self {
            test,
            server,
            startup,
            skills,
            dir,
        })
    }

    async fn refresh_with_startup_failures(&self, failures: usize) -> Result<()> {
        self.startup.fail_next_initialize_attempts(failures);
        let refresh = self
            .test
            .codex
            .refresh_cloud_plugins(CloudCatalogRefreshPolicy::Standard);
        tokio::pin!(refresh);
        tokio::select! {
            result = &mut refresh => panic!("expected pending catalog: {result:?}"),
            _ = wait_for_calendar_failure(&self.test.codex) => {}
        }
        assert_eq!(self.startup.initialize_attempts(), 1);
        // Let every server in the early publication finish before completing skills.
        wait_for_event(&self.test.codex, |event| {
            matches!(event, EventMsg::McpStartupComplete(_))
        })
        .await;
        self.skills.finish.notify_one();
        refresh.await?;
        Ok(())
    }

    async fn assert_start_counts(&self, cloud_attempts: usize) -> Result<()> {
        self.test.codex.shutdown_and_wait().await?;
        let starts = std::fs::read_to_string(self.dir.path().join("local-process-starts"))?;
        assert_eq!(starts.lines().count(), 1);
        assert_eq!(self.startup.initialize_attempts(), cloud_attempts);
        Ok(())
    }

    async fn assert_first_turn_uses_both_tools(&self) -> Result<()> {
        wait_for_event(&self.test.codex, |event| {
            matches!(event,
                EventMsg::McpStartupUpdate(update) if update.server == "calendar"
                    && matches!(update.status, codex_protocol::protocol::McpStartupStatus::Ready)
            )
        })
        .await;

        let response = mount_sse_sequence(
            &self.server,
            vec![
                sse(vec![
                    ev_response_created("resp-1"),
                    ev_function_call_with_namespace(
                        "local-call",
                        "mcp__local",
                        "echo",
                        r#"{"message":"hello"}"#,
                    ),
                    ev_function_call_with_namespace(
                        "cloud-call",
                        "mcp__calendar",
                        "calendar_list_events",
                        "{}",
                    ),
                    ev_completed("resp-1"),
                ]),
                sse(vec![
                    ev_response_created("resp-2"),
                    ev_assistant_message("msg-1", "done"),
                    ev_completed("resp-2"),
                ]),
            ],
        )
        .await;
        self.test
            .submit_text_turn("Echo hello locally and list calendar events")
            .await?;
        let requests = response.requests();
        let body = requests[0].body_json();
        assert!(namespace_child_tool(&body, "mcp__local", "echo").is_some());
        assert!(namespace_child_tool(&body, "mcp__calendar", "calendar_list_events").is_some());
        let calls =
            core_test_support::apps_test_server::recorded_apps_tool_calls(&self.server).await;
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["params"]["name"], "calendar_list_events");
        for (id, expected) in [
            ("local-call", json!({"echo": "ECHOING: hello", "env": null})),
            ("cloud-call", json!({"_codex_apps": null})),
        ] {
            let output = requests[1]
                .function_call_output_text(id)
                .expect("tool result");
            let (_, payload) = output
                .split_once("\nOutput:\n")
                .expect("wrapped MCP result");
            assert_eq!(serde_json::from_str::<Value>(payload)?, expected, "{id}");
        }
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rapid_mcp_refreshes_coalesce_to_the_latest_config() -> Result<()> {
    let server = responses::start_mock_server().await;
    let response = responses::mount_sse_once(
        &server,
        sse(vec![
            ev_response_created("resp-1"),
            ev_assistant_message("msg-1", "done"),
            ev_completed("resp-1"),
        ]),
    )
    .await;
    let contributor = Arc::new(CoalescingMcpContributor::new());
    let mut extensions = ExtensionRegistryBuilder::<Config>::new();
    extensions.mcp_server_contributor(contributor.clone());
    let test = core_test_support::test_codex::test_codex()
        .with_extensions(Arc::new(extensions.build()))
        .build(&server)
        .await?;

    contributor.block_next.store(true, Ordering::SeqCst);
    let current_config = test.codex.config().await;
    let _ = test
        .codex
        .refresh_runtime_config(
            current_config,
            config_with_mcp_marker(&test.config, "config-a"),
        )
        .await;
    tokio::time::timeout(Duration::from_secs(5), contributor.entered.acquire())
        .await
        .expect("configuration A should enter MCP projection")
        .expect("entered semaphore should remain open")
        .forget();

    let current_config = test.codex.config().await;
    let _ = test
        .codex
        .refresh_runtime_config(
            current_config,
            config_with_mcp_marker(&test.config, "config-b"),
        )
        .await;
    let current_config = test.codex.config().await;
    let _ = test
        .codex
        .refresh_runtime_config(
            current_config,
            config_with_mcp_marker(&test.config, "config-c"),
        )
        .await;
    contributor.release.add_permits(1);

    tokio::time::timeout(Duration::from_secs(5), contributor.entered.acquire())
        .await
        .expect("the coalesced refresh should project the latest configuration")
        .expect("entered semaphore should remain open")
        .forget();
    let observed = contributor
        .observed_markers
        .lock()
        .expect("observed markers lock should not be poisoned")
        .iter()
        .filter(|marker| marker.as_str() != "initial")
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(
        observed,
        vec!["config-a".to_string(), "config-c".to_string()]
    );

    test.submit_turn("bind the latest MCP state").await?;
    assert!(
        !contributor
            .observed_markers
            .lock()
            .expect("observed markers lock should not be poisoned")
            .iter()
            .any(|marker| marker == "config-b")
    );
    response.single_request();
    Ok(())
}

/// Deferred requests survive idle reconciliation and coalesce into a refresh after TurnStarted,
/// with the refreshed tools available to the next turn's first model request.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deferred_mcp_reprojection_waits_for_turn_start_and_binds_refreshed_tools() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = responses::start_mock_server().await;
    let apps_server = AppsTestServer::mount(&server).await?;
    let mcp_config = serde_json::from_value(json!({
        "url": format!("{}/api/codex/ps/mcp", apps_server.chatgpt_base_url),
        "required": true,
    }))?;
    let response = responses::mount_sse_once(
        &server,
        sse(vec![
            ev_response_created("resp-1"),
            ev_assistant_message("msg-1", "done"),
            ev_completed("resp-1"),
        ]),
    )
    .await;
    let contributor = Arc::new(CoalescingMcpContributor::new());
    let mut extensions = ExtensionRegistryBuilder::<Config>::new();
    extensions.mcp_server_contributor(contributor.clone());
    let mut builder = core_test_support::test_codex::test_codex()
        .with_extensions(Arc::new(extensions.build()))
        .with_config(|config| {
            config
                .mcp_servers
                .set(HashMap::from([("initial".to_string(), mcp_config)]))
                .expect("test config should allow MCP servers");
            config
                .features
                .enable(Feature::CodeModeOnly)
                .expect("test config should allow feature update");
            config.code_mode.direct_only_tool_namespaces = vec!["mcp__refreshed".to_string()];
        });
    let test = builder.build_with_auto_env(&server).await?;
    wait_for_mcp_server(&test.codex, "initial").await?;
    test.codex
        .mcp_server_status_snapshot(
            "initial",
            /*environment_id*/ None,
            McpSnapshotDetail::ToolsAndAuthOnly,
            /*expected_registration*/ None,
        )
        .await?;
    let initial_projections = contributor.observed_markers.lock().unwrap().len();

    *contributor.contributions.lock().unwrap() = vec![McpServerContribution::set(
        "refreshed".to_string(),
        Box::new(test.config.mcp_servers.get()["initial"].clone()),
    )];
    test.codex.reproject_mcp_on_next_turn();
    test.codex.reproject_mcp_on_next_turn();

    // Exercise ordinary reconciliation while idle; it must leave deferred work for the turn.
    test.codex
        .mcp_server_status_snapshot(
            "initial",
            /*environment_id*/ None,
            McpSnapshotDetail::ToolsAndAuthOnly,
            /*expected_registration*/ None,
        )
        .await?;
    assert_eq!(
        contributor.observed_markers.lock().unwrap().len(),
        initial_projections
    );

    *contributor.discovery_thread.lock().unwrap() = Some(Arc::downgrade(&test.codex));
    contributor.block_next.store(true, Ordering::SeqCst);
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "use the refreshed tools".to_string(),
            text_elements: Vec::new(),
        }]))
        .await?;
    tokio::time::timeout(Duration::from_secs(5), contributor.entered.acquire())
        .await
        .expect("the regular turn should start deferred discovery")?
        .forget();
    assert!(
        contributor.saw_turn_started.load(Ordering::SeqCst),
        "TurnStarted must already be queued when discovery begins"
    );
    assert!(response.requests().is_empty());
    contributor.release.add_permits(1);
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;

    assert_eq!(
        contributor.observed_markers.lock().unwrap().len(),
        initial_projections + 1,
        "repeated requests should cause only one deferred projection"
    );
    let body = response.single_request().body_json();
    assert!(
        namespace_child_tool(&body, "mcp__refreshed", "calendar_list_events").is_some(),
        "the first request must include the refreshed tool: {body}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn root_reconciliation_reuses_pending_apps_startup() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = responses::start_mock_server().await;
    let apps_server = AppsTestServer::mount_searchable(&server).await?;
    let gated_apps_mock = responses::start_mock_server().await;
    let (gated_apps_server, startup_control) =
        AppsTestServer::mount_with_startup_control(&gated_apps_mock).await?;
    let release_startup = startup_control.hold_next_successful_initialize();

    let response = responses::mount_sse_once(
        &server,
        sse(vec![
            ev_response_created("resp-1"),
            ev_assistant_message("msg-1", "done"),
            ev_completed("resp-1"),
        ]),
    )
    .await;
    let root_resolved = Arc::new(Semaphore::new(0));
    let mut extensions = ExtensionRegistryBuilder::new();
    extensions.mcp_server_contributor(Arc::new(AppsMcpServerContributor {
        id: "pending_apps_root_reconciliation_test",
        url: format!("{}/api/codex/ps/mcp", gated_apps_server.chatgpt_base_url),
        root_resolved: Some(Arc::clone(&root_resolved)),
    }));
    let mut builder = search_capable_apps_builder(apps_server.chatgpt_base_url)
        .with_extensions(Arc::new(extensions.build()))
        .with_config(|config| {
            config
                .features
                .enable(Feature::CodeModeOnly)
                .expect("test config should allow feature update");
            config.code_mode.direct_only_tool_namespaces =
                vec![SEARCH_CALENDAR_NAMESPACE.to_string()];
        });
    let test = builder.build_with_auto_env(&server).await?;
    tokio::time::timeout(Duration::from_secs(5), async {
        while startup_control.initialize_attempts() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("initial Apps startup should begin before root reconciliation");

    let selection = test
        .codex
        .environment_selections()
        .await
        .into_iter()
        .next()
        .expect("thread should select its executor environment");
    test.codex
        .environment_ready(
            &selection,
            EnvironmentConfig {
                environment_hooks: Default::default(),
                allow_login_shell: false,
                workspace_roots: selection.workspace_roots.clone(),
                permission_profile: PermissionProfileSnapshot::legacy(
                    test.config.permissions.permission_profile().clone(),
                ),
                shell_environment_policy: Default::default(),
                windows_sandbox_level: WindowsSandboxLevel::from_config(&test.config),
                windows_sandbox_type: test.config.permissions.windows_sandbox_type,
                use_legacy_landlock: test.config.features.use_legacy_landlock(),
                exec_policy: None,
                plugins: Default::default(),
                mcp_policy: None,
                network_policy: None,
                selected_capability_roots: vec![SelectedCapabilityRoot {
                    id: "calendar-root".to_string(),
                    location: CapabilityRootLocation::Environment {
                        environment_id: selection.environment_id.clone(),
                        path: selection.cwd.clone(),
                    },
                }],
            },
        )
        .await?;
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "inspect Calendar tools after root discovery".into(),
            text_elements: Vec::new(),
        }]))
        .await?;
    tokio::time::timeout(Duration::from_secs(5), root_resolved.acquire())
        .await
        .expect("root reconciliation should not wait for pending Apps startup")
        .expect("root reconciliation semaphore should remain open")
        .forget();
    assert_eq!(startup_control.initialize_attempts(), 1);

    release_startup
        .send(())
        .expect("initial Apps startup should remain in flight");
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;

    assert_eq!(startup_control.initialize_attempts(), 1);
    let list_requests = gated_apps_mock
        .received_requests()
        .await
        .expect("Apps mock server should capture requests")
        .into_iter()
        .filter(|request| {
            serde_json::from_slice::<Value>(&request.body)
                .ok()
                .and_then(|body| {
                    body.get("method")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .as_deref()
                == Some("tools/list")
        })
        .count();
    assert_eq!(list_requests, 1);
    let body = response.single_request().body_json();
    assert!(
        namespace_child_tool(
            &body,
            SEARCH_CALENDAR_NAMESPACE,
            SEARCH_CALENDAR_CREATE_TOOL,
        )
        .is_some(),
        "shared Apps tools should remain model-visible after root reconciliation: {body}"
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn timeout_refresh_replaces_pending_startup_and_reuses_ready_connection() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = responses::start_mock_server().await;
    let pending_mock = responses::start_mock_server().await;
    let (pending_server, pending_startup) =
        AppsTestServer::mount_with_startup_control(&pending_mock).await?;
    let release_startup = pending_startup.hold_next_successful_initialize();
    let ready_mock = responses::start_mock_server().await;
    let (ready_server, ready_startup) =
        AppsTestServer::mount_with_startup_control(&ready_mock).await?;
    let test = core_test_support::test_codex::test_codex()
        .with_config(move |config| {
            config
                .mcp_servers
                .set(
                    [("pending", pending_server), ("ready", ready_server)]
                        .into_iter()
                        .map(|(name, server)| {
                            (
                                name.to_string(),
                                serde_json::from_value(json!({
                                    "url": format!("{}/api/codex/ps/mcp", server.chatgpt_base_url),
                                    "startup_timeout_sec": 60,
                                }))
                                .expect("valid MCP config"),
                            )
                        })
                        .collect(),
                )
                .expect("test config should allow MCP servers");
        })
        .build_with_auto_env(&server)
        .await?;
    tokio::time::timeout(Duration::from_secs(5), async {
        while pending_startup.initialize_attempts() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("pending startup should begin before refresh");
    let ready_result = test
        .codex
        .call_mcp_tool(
            "ready",
            /*environment_id*/ None,
            "calendar_list_events",
            /*arguments*/ None,
            /*meta*/ None,
        )
        .await?;

    let current_config = test.codex.config().await;
    let mut refresh_config = test.config.clone();
    let mut servers = refresh_config.mcp_servers.get().clone();
    for config in servers.values_mut() {
        config.startup_timeout_sec = None;
    }
    refresh_config.mcp_servers.set(servers)?;
    let _ = test
        .codex
        .refresh_mcp_config(current_config, refresh_config)
        .await;
    // Publish without waiting for the held initialize to finish.
    let error = test
        .codex
        .read_mcp_resource(
            "unknown",
            /*environment_id*/ None,
            ReadResourceRequestParams::new("test://resource"),
        )
        .await
        .expect_err("the unknown server should not exist");
    assert_eq!(error.to_string(), "unknown MCP server 'unknown'");
    release_startup
        .send(())
        .expect("the mock initialize should remain held until publication");

    for name in ["pending", "ready"] {
        let result = test
            .codex
            .call_mcp_tool(
                name,
                /*environment_id*/ None,
                "calendar_list_events",
                /*arguments*/ None,
                /*meta*/ None,
            )
            .await?;
        assert_eq!(result, ready_result);
    }
    assert_eq!(
        (
            pending_startup.initialize_attempts(),
            ready_startup.initialize_attempts(),
        ),
        (2, 1)
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn codex_apps_resource_filter_sends_mime_type_on_each_page() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = responses::start_mock_server().await;
    let apps_server = AppsTestServer::mount_searchable(&server).await?;
    let first_resource = json!({
        "uri": "plugin://first",
        "name": "first",
        "mimeType": "mcp/plugin",
    });
    let second_resource = json!({
        "uri": "plugin://second",
        "name": "second",
        "mimeType": "mcp/plugin",
    });
    let first_response_resource = first_resource.clone();
    let second_response_resource = second_resource.clone();
    Mock::given(method("POST"))
        .and(path_regex("^/api/codex/ps/mcp/?$"))
        .and(body_partial_json(json!({ "method": "resources/list" })))
        .respond_with(move |request: &Request| {
            let body: Value = serde_json::from_slice(&request.body).expect("valid MCP request");
            let result = match body["params"]["cursor"].as_str() {
                None => json!({
                    "resources": [first_response_resource],
                    "nextCursor": "next-page",
                }),
                Some("next-page") => json!({ "resources": [second_response_resource] }),
                Some(cursor) => panic!("unexpected cursor: {cursor}"),
            };
            ResponseTemplate::new(200).set_body_json(json!({
                "jsonrpc": "2.0",
                "id": body["id"],
                "result": result,
            }))
        })
        .with_priority(1)
        .mount(&server)
        .await;

    let captured_client = Arc::new(Mutex::new(None));
    let mut extensions = ExtensionRegistryBuilder::<Config>::new();
    extensions.thread_lifecycle_contributor(Arc::new(McpResourceClientCapture {
        client: Arc::clone(&captured_client),
    }));
    let test = search_capable_apps_builder(apps_server.chatgpt_base_url)
        .with_extensions(Arc::new(extensions.build()))
        .build_with_auto_env(&server)
        .await?;
    wait_for_mcp_server(&test.codex, CODEX_APPS_MCP_SERVER_NAME).await?;
    let client = captured_client
        .lock()
        .expect("capture lock should not be poisoned")
        .clone()
        .expect("thread start should capture the MCP resource client");
    let expected_pages = [
        codex_mcp::McpResourcePage {
            resources: vec![serde_json::from_value(first_resource)?],
            next_cursor: Some("next-page".to_string()),
        },
        codex_mcp::McpResourcePage {
            resources: vec![serde_json::from_value(second_resource)?],
            next_cursor: None,
        },
    ];

    for (cursor, expected_page) in [
        (None, &expected_pages[0]),
        (Some("next-page".to_string()), &expected_pages[1]),
    ] {
        let page = client
            .list_codex_apps_resources(CodexAppsResourceListParams {
                cursor,
                mime_type: "mcp/plugin".to_string(),
            })
            .await?;
        assert_eq!(page, *expected_page);
    }

    let requests = server.received_requests().await.expect("recorded requests");
    let params = requests
        .iter()
        .filter_map(|request| serde_json::from_slice::<Value>(&request.body).ok())
        .filter(|body| body["method"] == "resources/list")
        .map(|body| {
            let mut params = body["params"].as_object().cloned().unwrap_or_default();
            // The transport adds progress metadata independently of the filter.
            params.remove("_meta");
            Value::Object(params)
        })
        .collect::<Vec<_>>();
    assert_eq!(
        params,
        vec![
            json!({ "mimeType": "mcp/plugin" }),
            json!({ "cursor": "next-page", "mimeType": "mcp/plugin" }),
        ]
    );
    test.codex.shutdown_and_wait().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn codex_apps_resource_filter_rejects_extension_name_collision() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = responses::start_mock_server().await;
    let apps_server = AppsTestServer::mount_searchable(&server).await?;
    let captured_client = Arc::new(Mutex::new(None));
    let mut extensions = ExtensionRegistryBuilder::<Config>::new();
    extensions.mcp_server_contributor(Arc::new(AppsMcpServerContributor {
        id: "test-extension",
        url: format!("{}/api/codex/ps/mcp", apps_server.chatgpt_base_url),
        root_resolved: None,
    }));
    extensions.thread_lifecycle_contributor(Arc::new(McpResourceClientCapture {
        client: Arc::clone(&captured_client),
    }));
    let test = search_capable_apps_builder(apps_server.chatgpt_base_url)
        .with_extensions(Arc::new(extensions.build()))
        .build_with_auto_env(&server)
        .await?;
    wait_for_mcp_server(&test.codex, CODEX_APPS_MCP_SERVER_NAME).await?;
    let client = captured_client
        .lock()
        .expect("capture lock should not be poisoned")
        .clone()
        .expect("thread start should capture the MCP resource client");
    assert!(client.has_server(CODEX_APPS_MCP_SERVER_NAME).await);

    let error = client
        .list_codex_apps_resources(CodexAppsResourceListParams {
            cursor: None,
            mime_type: "mcp/plugin".to_string(),
        })
        .await
        .expect_err("an extension named codex_apps must not inherit the Apps resource filter");
    assert_eq!(
        error.to_string(),
        "MCP server 'codex_apps' is not registered by the hosted runtime"
    );
    let requests = server.received_requests().await.expect("recorded requests");
    assert!(
        !requests.iter().any(|request| {
            serde_json::from_slice::<Value>(&request.body)
                .is_ok_and(|body| body["method"] == "resources/list")
        }),
        "an extension named codex_apps must not receive filtered resource requests"
    );
    test.codex.shutdown_and_wait().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn out_of_band_resource_read_reconciles_the_published_mcp_runtime() -> Result<()> {
    let server = responses::start_mock_server().await;

    let captured_client = Arc::new(Mutex::new(None));
    let mut extensions = ExtensionRegistryBuilder::<Config>::new();
    extensions.thread_lifecycle_contributor(Arc::new(McpResourceClientCapture {
        client: Arc::clone(&captured_client),
    }));
    let test = core_test_support::test_codex::test_codex()
        .with_extensions(Arc::new(extensions.build()))
        .build(&server)
        .await?;
    let resource_client = captured_client
        .lock()
        .expect("capture lock should not be poisoned")
        .clone()
        .expect("thread start should capture the MCP resource client");
    assert!(!resource_client.has_server("refreshed").await);

    let current_config = test.codex.config().await;
    let mut refresh_config = test.config.clone();
    let user_config_path = refresh_config.codex_home.join("config.toml");
    let user_config: toml::Value = toml::from_str(&format!(
        r#"
[mcp_servers.refreshed]
url = "{}/mcp"
startup_timeout_sec = 0.1
"#,
        server.uri()
    ))?;
    let refreshed_servers = user_config
        .get("mcp_servers")
        .cloned()
        .map(HashMap::<String, codex_config::types::McpServerConfig>::deserialize)
        .transpose()?
        .expect("test config should define MCP servers");
    refresh_config
        .mcp_servers
        .set(refreshed_servers)
        .expect("test config should allow MCP servers");
    refresh_config.config_layer_stack = refresh_config
        .config_layer_stack
        .with_user_config(&user_config_path, user_config)?;
    let _ = test
        .codex
        .refresh_runtime_config(current_config, refresh_config)
        .await;
    test.codex.submit(Op::RefreshMcpServers).await?;

    let _ = test
        .codex
        .read_mcp_resource(
            "refreshed",
            /*environment_id*/ None,
            ReadResourceRequestParams::new("test://resource"),
        )
        .await;
    assert!(resource_client.has_server("refreshed").await);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn apps_tool_pages_expose_shared_connector_namespaces_to_the_model() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = responses::start_mock_server().await;
    let apps_server = AppsTestServer::mount_searchable(&server).await?;
    Mock::given(method("POST"))
        .and(path_regex("^/api/codex/ps/mcp/?$"))
        .and(body_partial_json(json!({"method": "tools/list"})))
        .respond_with(|request: &Request| {
            let body: Value = request.body_json().expect("tools/list request");
            let cursor = body["params"]["cursor"].as_str();
            let (id, name, description) = match cursor {
                None => ("connector_a", "Calendar", "Plan events."),
                Some("page2") => ("connector_b", "Notes", "Find notes."),
                _ => panic!("unexpected tools/list cursor: {cursor:?}"),
            };
            let mut result = json!({
                "tools": [{
                    "name": format!("{id}.search"),
                    "description": "Search records.",
                    "inputSchema": {"type": "object"},
                    "_meta": {"connector_id": id}
                }],
                "_meta": {"openai/apps": [{
                    "connectorId": id,
                    "connectorName": name,
                    "connectorDescription": description
                }]}
            });
            if cursor.is_none() {
                result["nextCursor"] = json!("page2");
            }
            ResponseTemplate::new(200).set_body_json(json!({
                "jsonrpc": "2.0", "id": body["id"], "result": result
            }))
        })
        .with_priority(1)
        .mount(&server)
        .await;
    let response = mount_sse_sequence(&server, completed_response_sequence(/*count*/ 1)).await;
    let mut builder = search_capable_apps_builder(apps_server.chatgpt_base_url)
        .with_config(configure_mcp_only_deferred_tools);
    let test = builder.build_with_auto_env(&server).await?;
    wait_for_mcp_server(&test.codex, CODEX_APPS_MCP_SERVER_NAME).await?;
    test.submit_turn("Which apps are available?").await?;

    let tools_state = tools_state_sections(&response.single_request()).join("\n");
    assert!(
        tools_state.contains("- mcp__codex_apps__calendar: Plan events."),
        "{tools_state}"
    );
    assert!(
        tools_state.contains("- mcp__codex_apps__notes: Find notes."),
        "{tools_state}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn elevated_apps_catalog_limit_requires_host_owned_registration() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let codex_home = Arc::new(TempDir::new()?);
    for extension_id in [None, Some("hosted_plugin_runtime"), Some("test-extension")] {
        let server = responses::start_mock_server().await;
        let apps_server = AppsTestServer::mount_searchable(&server).await?;
        let tools = Arc::new(
            (0..2_603)
                .map(|index| {
                    json!({
                        "name": format!("calendar_catalog_tool_{index}"),
                        "description": format!("Read calendar catalog entry {index}."),
                        "inputSchema": {
                            "type": "object",
                            "properties": {},
                            "additionalProperties": false,
                        },
                        "_meta": {
                            "connector_id": "calendar",
                            "connector_name": "Calendar",
                            "connector_description": "Plan events and manage your calendar.",
                        },
                    })
                })
                .collect::<Vec<_>>(),
        );
        Mock::given(method("POST"))
            .and(path_regex("^/api/codex/ps/mcp/?$"))
            .and(body_partial_json(json!({ "method": "tools/list" })))
            .respond_with(move |request: &Request| {
                let body: Value = serde_json::from_slice(&request.body)
                    .expect("Apps tools/list should be a valid JSON-RPC request");
                ResponseTemplate::new(200).set_body_json(json!({
                    "jsonrpc": "2.0",
                    "id": body.get("id").cloned().unwrap_or(Value::Null),
                    "result": {
                        "tools": tools.as_ref(),
                    },
                }))
            })
            .with_priority(1)
            .mount(&server)
            .await;

        let mut builder = search_capable_apps_builder(apps_server.chatgpt_base_url.clone())
            .with_home(Arc::clone(&codex_home));
        if let Some(id) = extension_id {
            let mut extensions = ExtensionRegistryBuilder::new();
            extensions.mcp_server_contributor(Arc::new(AppsMcpServerContributor {
                id,
                url: format!("{}/api/codex/ps/mcp", apps_server.chatgpt_base_url),
                root_resolved: None,
            }));
            builder = builder.with_extensions(Arc::new(extensions.build()));
        }
        let test = builder.build_with_auto_env(&server).await?;
        let startup = wait_for_mcp_server(&test.codex, CODEX_APPS_MCP_SERVER_NAME).await;

        if extension_id == Some("test-extension") {
            let error = startup.expect_err("an extension must retain the standard catalog limit");
            assert!(
                error.to_string().contains("catalog limit of 2048 items"),
                "an extension named codex_apps must not inherit the trusted Apps limit: {error}"
            );
            continue;
        }

        startup?;
        let response = responses::mount_sse_once(
            &server,
            sse(vec![
                ev_response_created("resp-1"),
                ev_assistant_message("msg-1", "done"),
                ev_completed("resp-1"),
            ]),
        )
        .await;
        test.submit_turn("inspect the large Apps tool catalog")
            .await?;
        let request = response.single_request();
        assert!(
            request.body_json()["tools"]
                .as_array()
                .is_some_and(|tools| { tools.iter().any(|tool| tool["type"] == "tool_search") }),
            "large Apps catalogs should remain discoverable through tool_search"
        );
        assert!(
            tools_state_sections(&request)
                .iter()
                .any(|text| text.contains("mcp__codex_apps__calendar")),
            "the accepted Apps catalog should remain model-discoverable in world state"
        );
        test.codex.shutdown_and_wait().await?;
    }

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn code_mode_only_exposes_direct_model_only_mcp_namespaces() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = responses::start_mock_server().await;
    let apps_server = AppsTestServer::mount_searchable(&server).await?;
    let response = responses::mount_sse_once(
        &server,
        sse(vec![
            ev_response_created("resp-1"),
            ev_assistant_message("msg-1", "done"),
            ev_completed("resp-1"),
        ]),
    )
    .await;

    let mut builder = search_capable_apps_builder(apps_server.chatgpt_base_url.clone())
        .with_config(move |config| {
            config
                .features
                .enable(Feature::CodeModeOnly)
                .expect("test config should allow feature update");
            config.code_mode.direct_only_tool_namespaces =
                vec![SEARCH_CALENDAR_NAMESPACE.to_string()];
        });
    let test = builder.build(&server).await?;
    test.submit_turn("inspect directly exposed MCP tools")
        .await?;
    let body = response.single_request().body_json();
    let tools = body
        .get("tools")
        .and_then(Value::as_array)
        .expect("request should contain tools");

    assert!(
        namespace_child_tool(
            &body,
            SEARCH_CALENDAR_NAMESPACE,
            SEARCH_CALENDAR_CREATE_TOOL,
        )
        .is_some(),
        "configured MCP namespace should remain top-level: {body}"
    );
    assert!(
        !tools.iter().any(|tool| {
            tool.get("name")
                .or_else(|| tool.get("type"))
                .and_then(Value::as_str)
                == Some("tool_search")
        }),
        "configured MCP namespace should not be deferred: {body}"
    );
    let exec_description = tools.iter().find_map(|tool| {
        (tool.get("name").and_then(Value::as_str) == Some("exec"))
            .then(|| tool.get("description").and_then(Value::as_str))
            .flatten()
    });
    assert!(
        exec_description.is_some_and(|description| {
            !description.contains("mcp__codex_apps__calendar_create_event(args:")
        }),
        "direct-model-only MCP namespace should not be available through exec: {body}"
    );

    Ok(())
}

#[test_case::test_case(false; "responses")]
#[test_case::test_case(true; "responses_lite")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn code_mode_refreshes_direct_tool_routing_between_turns(
    use_responses_lite: bool,
) -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = responses::start_mock_server().await;
    let apps = AppsTestServer::mount_searchable(&server).await?;
    let calendar = vec![SEARCH_CALENDAR_NAMESPACE.to_owned()];
    let cases = [
        (None, false),
        (Some(calendar.clone()), true),
        (Some(Vec::new()), false),
        (Some(calendar), true),
        (None, false),
    ];
    let responses = mount_sse_sequence(&server, completed_response_sequence(cases.len())).await;
    let test = search_capable_apps_builder(apps.chatgpt_base_url)
        .with_model_info_override("gpt-5.5", move |model| {
            model.use_responses_lite = use_responses_lite
        })
        .with_config(|config| {
            config
                .features
                .enable(Feature::CodeModeOnly)
                .expect("enable code mode only");
            config
                .features
                .enable(Feature::IncrementalTools)
                .expect("enable incremental tools");
        })
        .build(&server)
        .await?;

    let mut previous_input = Vec::new();
    for (index, (direct_only_tool_namespaces, expect_direct)) in cases.into_iter().enumerate() {
        test.codex
            .start_or_steer_turn(
                TurnInputRequest::user_input(vec![UserInput::Text {
                    text: "inspect calendar tools".into(),
                    text_elements: Vec::new(),
                }])
                .on_start(TurnStartOptions {
                    direct_only_tool_namespaces,
                    ..Default::default()
                }),
            )
            .await?;
        wait_for_event(&test.codex, |event| {
            matches!(event, EventMsg::TurnComplete(_))
        })
        .await;
        let requests = responses.requests();
        assert_eq!(requests.len(), index + 1);
        let body = requests[index].body_json();
        let declares_calendar = |item: &Value| {
            namespace_child_tool(item, SEARCH_CALENDAR_NAMESPACE, SEARCH_CALENDAR_CREATE_TOOL)
                .is_some()
        };
        if use_responses_lite {
            let input = body["input"].as_array().expect("Responses Lite input");
            assert!(
                input.starts_with(&previous_input),
                "history changed on turn {index}"
            );
            let appended = &input[previous_input.len()..];
            assert_eq!(
                appended
                    .iter()
                    .filter(|item| item["type"] == "additional_tools")
                    .any(declares_calendar),
                expect_direct,
                "calendar declaration on turn {index}",
            );
            if index > 0 && !expect_direct {
                let deferred = format!(
                    "- {SEARCH_CALENDAR_NAMESPACE}.{SEARCH_CALENDAR_CREATE_TOOL} → mcp__codex_apps__calendar_create_event"
                );
                assert!(
                    appended.iter().any(|item| {
                        item["role"] == "developer"
                            && item["content"][0]["text"].as_str().is_some_and(|text| {
                                text.contains("now deferred")
                                    && text.lines().any(|line| line == deferred)
                            })
                    }),
                    "missing calendar deferral on turn {index}"
                );
            }
            previous_input.clone_from(input);
        } else {
            assert_eq!(
                declares_calendar(&body),
                expect_direct,
                "calendar exposure on turn {index}"
            );
        }
    }
    Ok(())
}

// Keep spawned tasks on the thread with the scoped tracing subscriber.
#[tokio::test(flavor = "current_thread")]
async fn deferred_tool_world_state_tracks_initial_unchanged_and_removed_namespaces() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let counters = McpCacheCounters::default();
    // Keep concurrent tests without a subscriber from caching these callsites as disabled.
    let _interest_cache_guard =
        tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let _tracing = tracing_subscriber::registry()
        .with(counters.clone())
        .set_default();
    let server = responses::start_mock_server().await;
    let apps_server = AppsTestServer::mount_searchable(&server).await?;
    let response = mount_sse_sequence(&server, completed_response_sequence(/*count*/ 3)).await;
    let mut builder = search_capable_apps_builder(apps_server.chatgpt_base_url.clone())
        .with_config(configure_mcp_only_deferred_tools);
    let test = builder.build_with_auto_env(&server).await?;
    wait_for_mcp_server(&test.codex, CODEX_APPS_MCP_SERVER_NAME).await?;

    test.submit_turn("inspect initially available deferred tools")
        .await?;
    let initial_captures = counters.binding_captures.load(Ordering::SeqCst);
    let initial_handlers = counters.search_handler_constructions.load(Ordering::SeqCst);
    assert!(
        initial_captures > 0,
        "the initial turn must capture an MCP binding"
    );
    assert!(
        initial_handlers > 0,
        "the initial turn must construct a tool search handler"
    );

    // Publish a new catalog revision with the same metadata from the ready client.
    test.codex.refresh_codex_apps_tools().await?;
    test.submit_turn("inspect unchanged deferred tools").await?;
    assert!(
        counters.binding_captures.load(Ordering::SeqCst) > initial_captures,
        "the follow-up must capture a new binding after the refresh"
    );
    assert_eq!(
        counters.search_handler_constructions.load(Ordering::SeqCst),
        initial_handlers,
        "equivalent bindings must preserve MCP handlers and reuse the tool search handler"
    );

    let current_config = test.codex.config().await;
    let mut refresh_config = test.config.clone();
    let user_config_path = refresh_config.codex_home.join("config.toml");
    let user_config = toml::from_str(
        r#"
[apps.calendar]
enabled = false
"#,
    )?;
    refresh_config.config_layer_stack = refresh_config
        .config_layer_stack
        .with_user_config(&user_config_path, user_config)?;
    let _ = test
        .codex
        .refresh_runtime_config(current_config, refresh_config)
        .await;
    test.codex.submit(Op::RefreshMcpServers).await?;
    test.submit_turn("inspect removed deferred tools").await?;

    let requests = response.requests();
    assert_eq!(requests.len(), 3);
    assert!(
        requests[2].body_json()["tools"]
            .as_array()
            .expect("model request tools")
            .iter()
            .all(|tool| tool["type"] != "tool_search"),
        "removing all deferred tools must stop advertising the cached search tool"
    );
    let tools_states = requests
        .iter()
        .map(tools_state_sections)
        .collect::<Vec<_>>();
    assert_eq!(tools_states[0], tools_states[1]);
    assert_eq!(tools_states[2].len(), 2);
    assert!(tools_states[2][1].contains("Removed deferred tool namespaces:\n"));
    assert!(tools_states[2][1].contains("No deferred tool namespaces remain.\n"));
    insta::assert_snapshot!(
        "deferred_tools_initial_unchanged_and_removed",
        format_labeled_requests_snapshot(
            "Initially available deferred tools remain unchanged until disabling Calendar removes them.",
            &[
                ("Initially available", &requests[0]),
                ("Unchanged follow-up", &requests[1]),
                ("Removed and empty", &requests[2]),
            ],
        )
    );

    test.codex.shutdown_and_wait().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn initially_empty_deferred_tool_world_state_is_not_rendered_or_persisted() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = responses::start_mock_server().await;
    let response = mount_sse_sequence(&server, completed_response_sequence(/*count*/ 1)).await;
    let mut builder =
        core_test_support::test_codex::test_codex().with_config(configure_mcp_only_deferred_tools);
    let test = builder.build_with_auto_env(&server).await?;
    test.submit_turn("inspect empty deferred tools").await?;

    let request = response.single_request();
    assert!(tools_state_sections(&request).is_empty());
    test.codex.ensure_rollout_materialized().await;
    test.codex.flush_rollout().await?;
    let rollout_path = test.codex.rollout_path().expect("rollout path");
    let world_states = tokio::fs::read_to_string(rollout_path)
        .await?
        .lines()
        .map(codex_rollout::parse_rollout_line)
        .collect::<serde_json::Result<Vec<_>>>()?
        .into_iter()
        .filter_map(|line| match line.item {
            RolloutItem::WorldState(item) => Some(item.state),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(!world_states.is_empty());
    assert!(
        world_states
            .iter()
            .all(|state| state.get("tools").is_none())
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deferred_tool_world_state_survives_resume_without_duplicate_updates() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = responses::start_mock_server().await;
    let apps_server = AppsTestServer::mount_searchable(&server).await?;
    let response = mount_sse_sequence(&server, completed_response_sequence(/*count*/ 2)).await;
    let mut builder = search_capable_apps_builder(apps_server.chatgpt_base_url.clone())
        .with_config(configure_mcp_only_deferred_tools);
    let initial = builder.build_with_auto_env(&server).await?;
    wait_for_mcp_server(&initial.codex, CODEX_APPS_MCP_SERVER_NAME).await?;
    initial
        .submit_turn("inspect deferred tools before resume")
        .await?;

    initial.codex.ensure_rollout_materialized().await;
    initial.codex.flush_rollout().await?;
    let rollout_path = initial
        .session_configured
        .rollout_path
        .clone()
        .expect("rollout path");
    let persisted_tools = tokio::fs::read_to_string(&rollout_path)
        .await?
        .lines()
        .map(codex_rollout::parse_rollout_line)
        .collect::<serde_json::Result<Vec<_>>>()?
        .into_iter()
        .filter_map(|line| match line.item {
            RolloutItem::WorldState(item) => item.state.get("tools").cloned(),
            _ => None,
        })
        .next_back()
        .expect("rollout should persist the deferred tools world state");
    assert_eq!(
        persisted_tools,
        json!({
            "mcp__codex_apps__calendar": "Plan events and manage your calendar."
        })
    );
    let mut resume_builder = search_capable_apps_builder(apps_server.chatgpt_base_url)
        .with_config(configure_mcp_only_deferred_tools);
    let resumed = resume_builder.restart(&server, &initial).await?;
    drop(initial);
    wait_for_mcp_server(&resumed.codex, CODEX_APPS_MCP_SERVER_NAME).await?;
    resumed
        .submit_turn("inspect unchanged deferred tools after resume")
        .await?;

    let requests = response.requests();
    assert_eq!(requests.len(), 2);
    let tools_states = requests
        .iter()
        .map(tools_state_sections)
        .collect::<Vec<_>>();
    assert_eq!(tools_states[0], tools_states[1]);
    assert_eq!(tools_states[0].len(), 1);
    assert!(tools_states[0][0].contains(SEARCH_CALENDAR_NAMESPACE));
    insta::assert_snapshot!(
        "deferred_tools_resume_without_duplicate_update",
        context_snapshot::format_context_snapshot(
            "Persisted deferred tools remain unchanged after resuming the thread.",
            &[
                SnapshotEntry::items(&requests[0].input()).labeled("Before resume"),
                SnapshotEntry::items(&requests[1].input()).labeled("After resume"),
            ],
            &ContextSnapshotOptions::default().rewrite_known_segments(),
        )
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn apps_guidance_and_deferred_namespace_appear_after_recovery_within_a_turn() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = responses::start_mock_server().await;
    // Wiremock has one server thread, so isolate the held MCP response from model/app discovery.
    let apps_server_mock = responses::start_mock_server().await;
    let (gated_apps_server, startup_control) =
        AppsTestServer::mount_with_startup_control(&apps_server_mock).await?;
    let apps_server = AppsTestServer::mount_searchable(&server).await?;
    startup_control.fail_next_initialize_attempts(/*attempts*/ 1);
    let release_apps_recovery = startup_control.hold_next_successful_initialize();
    let mut extensions = ExtensionRegistryBuilder::new();
    extensions.mcp_server_contributor(Arc::new(AppsMcpServerContributor {
        id: "deferred_apps_recovery_test",
        url: format!("{}/api/codex/ps/mcp", gated_apps_server.chatgpt_base_url),
        root_resolved: None,
    }));
    let call_id = "pause-for-apps";
    let response = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_response_created("resp-1"),
                ev_function_call(
                    call_id,
                    "request_user_input",
                    &json!({
                        "questions": [{
                            "id": "continue",
                            "header": "Continue",
                            "question": "Continue after Apps recovers?",
                            "options": [{
                                "label": "Yes (Recommended)",
                                "description": "Continue the test."
                            }, {
                                "label": "No",
                                "description": "Stop the test."
                            }]
                        }]
                    })
                    .to_string(),
                ),
                ev_completed("resp-1"),
            ]),
            sse(vec![
                ev_response_created("resp-2"),
                ev_assistant_message("msg-2", "done"),
                ev_completed("resp-2"),
            ]),
        ],
    )
    .await;
    let mut builder = search_capable_apps_builder(apps_server.chatgpt_base_url.clone())
        .with_extensions(Arc::new(extensions.build()))
        .with_config(|config| {
            config.update_plan_enabled = true;
            config
                .features
                .enable(Feature::DefaultModeRequestUserInput)
                .expect("test config should allow feature update");
            config
                .features
                .enable(Feature::DeferredToolWorldState)
                .expect("test config should allow feature update");
        });
    let test = builder.build(&server).await?;

    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "use an app after it recovers".into(),
            text_elements: Vec::new(),
        }]))
        .await?;
    let EventMsg::RequestUserInput(request) = wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::RequestUserInput(_))
    })
    .await
    else {
        unreachable!("wait_for_event should return the request-user-input event")
    };

    let initial_requests = response.requests();
    assert_eq!(initial_requests.len(), 1);
    let initial_request = &initial_requests[0];
    assert_eq!(
        initial_request
            .message_input_texts("developer")
            .iter()
            .filter(|text| text.contains("<apps_instructions>"))
            .count(),
        0
    );
    let initial_tools_state = initial_request
        .message_input_texts("developer")
        .into_iter()
        .find(|text| text.contains("<tools>"))
        .expect("initial request should contain tools world state");
    assert!(
        !initial_tools_state.contains(SEARCH_CALENDAR_NAMESPACE),
        "Calendar namespace should not be advertised before recovery: {initial_tools_state}"
    );

    release_apps_recovery
        .send(())
        .expect("background Apps recovery should still be waiting");
    let duration_ms = core_test_support::wait_for_event_match(&test.codex, |event| match event {
        EventMsg::McpStartupUpdate(update)
            if update.server == CODEX_APPS_MCP_SERVER_NAME
                && matches!(
                    update.status,
                    codex_protocol::protocol::McpStartupStatus::Ready
                ) =>
        {
            Some(update.duration_ms)
        }
        _ => None,
    })
    .await;
    assert!(
        duration_ms.is_some(),
        "Apps recovery should report its own startup duration"
    );

    test.codex
        .answer_question(
            &request,
            RequestUserInputResponse {
                answers: HashMap::from([(
                    "continue".to_string(),
                    RequestUserInputAnswer {
                        answers: vec!["Yes (Recommended)".to_string()],
                    },
                )]),
            },
        )
        .await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;

    let requests = response.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[1]
            .message_input_texts("developer")
            .iter()
            .filter(|text| text.contains("<apps_instructions>"))
            .count(),
        1
    );
    let recovered_tools_state = requests[1]
        .message_input_texts("developer")
        .into_iter()
        .find(|text| text.contains("Added deferred tool namespaces:"))
        .expect("recovered request should contain a tools world-state delta");
    assert!(
        recovered_tools_state.contains(&format!(
            "- {SEARCH_CALENDAR_NAMESPACE}: Plan events and manage your calendar."
        )),
        "Calendar namespace and description should be added after recovery: {recovered_tools_state}"
    );
    let recovered_body = requests[1].body_json();
    assert!(
        namespace_child_tool(
            &recovered_body,
            SEARCH_CALENDAR_NAMESPACE,
            SEARCH_CALENDAR_CREATE_TOOL,
        )
        .is_none(),
        "deferred Calendar namespace should not be directly advertised: {recovered_body}"
    );
    assert!(
        recovered_body["tools"].as_array().is_some_and(|tools| {
            tools
                .iter()
                .any(|tool| tool.get("type").and_then(Value::as_str) == Some("tool_search"))
        }),
        "recovered request should advertise tool_search: {recovered_body}"
    );
    assert_eq!(startup_control.initialize_attempts(), 2);
    insta::assert_snapshot!(
        "deferred_tools_recover_during_sampling",
        format_labeled_requests_snapshot(
            "Deferred namespaces appear after Apps recovers between sampling requests.",
            &[
                ("Apps unavailable", &requests[0]),
                ("Apps recovered", &requests[1]),
            ],
        )
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn code_mode_discovered_apps_tool_survives_startup_failure_and_recovers() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = responses::start_mock_server().await;
    // Holding MCP initialization must not block inference or connector directory requests.
    let mcp_server = responses::start_mock_server().await;
    let (gated_apps, startup) = AppsTestServer::mount_with_startup_control(&mcp_server).await?;
    let apps = AppsTestServer::mount_searchable(&server).await?;
    let mut extensions = ExtensionRegistryBuilder::new();
    extensions.mcp_server_contributor(Arc::new(AppsMcpServerContributor {
        id: "hosted_plugin_runtime",
        url: format!("{}/api/codex/ps/mcp", gated_apps.chatgpt_base_url),
        root_resolved: None,
    }));
    let extensions = Arc::new(extensions.build());
    let code_mode_host = codex_utils_cargo_bin::cargo_bin("codex-code-mode-host")?;
    let builder = || {
        search_capable_apps_builder(apps.chatgpt_base_url.clone())
            .with_extensions(Arc::clone(&extensions))
            .with_code_mode_host_program(code_mode_host.clone())
            .with_model_info_override("gpt-5.5", |model| {
                model.tool_mode = Some(codex_protocol::openai_models::ToolMode::CodeMode);
            })
            .with_config(|config| {
                config.permissions.approval_policy = Constrained::allow_any(AskForApproval::Never);
                config
                    .features
                    .enable(Feature::CodeMode)
                    .expect("test config should allow Code Mode");
                config
                    .features
                    .enable(Feature::CodeModeHost)
                    .expect("test config should allow the Code Mode host");
                config
                    .features
                    .enable(Feature::DefaultModeRequestUserInput)
                    .expect("test config should allow user input");
            })
    };
    let warm = builder().build_with_auto_env(&server).await?;
    wait_for_mcp_server(&warm.codex, CODEX_APPS_MCP_SERVER_NAME).await?;
    warm.codex.ensure_rollout_materialized().await;

    // Restart with the persisted catalog and hold discovery until the model has used it.
    // Queue recovery too: startup schedules its retry immediately after reporting failure.
    let initial_startup = startup.hold_next_successful_initialize();
    let recovery = startup.hold_next_successful_initialize();
    let test = builder().restart_with_auto_env(&server, &warm).await?;
    let question = json!({
        "questions": [{
            "id": "continue",
            "header": "Continue",
            "question": "Continue the tool call?",
            "options": [
                {"label": "Yes (Recommended)", "description": "Continue."},
                {"label": "No", "description": "Stop."}
            ]
        }]
    });
    let response = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_response_created("discover"),
                ev_custom_tool_call(
                    "discover",
                    "exec",
                    "const tool = ALL_TOOLS.find(t => t.name.endsWith('list_events'));\n\
                     store('calendar-tool', tool.name); text(tool.name);",
                ),
                ev_completed("discover"),
            ]),
            sse(vec![
                ev_response_created("after-discovery"),
                ev_function_call(
                    "after-discovery",
                    "request_user_input",
                    &question.to_string(),
                ),
                ev_completed("after-discovery"),
            ]),
            sse(vec![
                ev_response_created("invoke"),
                ev_custom_tool_call(
                    "invoke",
                    "exec",
                    "const pending = tools[load('calendar-tool')]({});\n\
                     yield_control();\n\
                     text(await pending);",
                ),
                ev_completed("invoke"),
            ]),
            sse(vec![
                ev_response_created("after-invocation"),
                ev_function_call(
                    "after-invocation",
                    "request_user_input",
                    &question.to_string(),
                ),
                ev_completed("after-invocation"),
            ]),
        ],
    )
    .await;
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "Discover Calendar, then list events.".into(),
            text_elements: Vec::new(),
        }]))
        .await?;
    let EventMsg::RequestUserInput(discovered) = wait_for_event(&test.codex, |event| {
        assert!(
            !matches!(event, EventMsg::TurnComplete(_)),
            "turn ended before discovering the cached tool"
        );
        matches!(event, EventMsg::RequestUserInput(_))
    })
    .await
    else {
        unreachable!()
    };

    // Dropping the held response fails it; fail the transport retry as well.
    startup.fail_next_initialize_attempts(/*attempts*/ 1);
    drop(initial_startup);
    wait_for_event(&test.codex, |event| {
        matches!(
            event, EventMsg::McpStartupUpdate(update)
                if update.server == CODEX_APPS_MCP_SERVER_NAME
                    && matches!(update.status, codex_protocol::protocol::McpStartupStatus::Failed { .. })
        )
    })
    .await;
    test.codex
        .answer_question(
            &discovered,
            RequestUserInputResponse {
                answers: HashMap::from([(
                    "continue".to_string(),
                    RequestUserInputAnswer {
                        answers: vec!["Yes (Recommended)".to_string()],
                    },
                )]),
            },
        )
        .await?;

    // This prompt is after the invocation in the second cell: the function must still exist,
    // and waiting for its connection must leave unrelated tools able to execute.
    let EventMsg::RequestUserInput(invoked) = wait_for_event(&test.codex, |event| {
        assert!(
            !matches!(event, EventMsg::TurnComplete(_)),
            "turn ended before invoking the cached tool"
        );
        matches!(event, EventMsg::RequestUserInput(_))
    })
    .await
    else {
        unreachable!()
    };
    let requests = response.requests();
    assert_eq!(requests.len(), 4);
    assert!(
        super::code_mode::custom_tool_output_last_non_empty_text(&requests[1], "discover")
            .expect("discovery should return the cached tool name")
            .ends_with("list_events")
    );
    let running = super::code_mode::custom_tool_output_last_non_empty_text(&requests[3], "invoke")
        .expect("the invocation should wait for Apps recovery");
    let cell_id = running
        .strip_prefix("Script running with cell ID ")
        .and_then(|text| text.lines().next())
        .expect("invoking the discovered function should yield, not fail");
    let finished = responses::mount_function_call_agent_response(
        &server,
        "finish",
        &json!({"cell_id": cell_id, "yield_time_ms": 10_000}).to_string(),
        "wait",
    )
    .await;
    recovery
        .send(())
        .expect("the shared Apps retry should still be waiting");
    test.codex
        .answer_question(
            &invoked,
            RequestUserInputResponse {
                answers: HashMap::from([(
                    "continue".to_string(),
                    RequestUserInputAnswer {
                        answers: vec!["Yes (Recommended)".to_string()],
                    },
                )]),
            },
        )
        .await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;

    let output = finished
        .completion
        .single_request()
        .function_call_output("finish");
    assert!(
        output["output"]
            .as_array()
            .expect("wait should return Code Mode content items")
            .iter()
            .any(|item| item["text"]
                .as_str()
                .is_some_and(|text| text.contains("called calendar_list_events"))),
        "{output}"
    );
    let calls = core_test_support::apps_test_server::recorded_apps_tool_calls(&mcp_server).await;
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["params"]["name"], "calendar_list_events");
    assert_eq!(startup.initialize_attempts(), 4);
    test.codex.shutdown_and_wait().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn later_follow_up_uses_background_recovered_apps_after_mid_thread_startup_failures()
-> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = responses::start_mock_server().await;
    let (apps_server, startup_control) =
        AppsTestServer::mount_with_startup_control(&server).await?;
    let response = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_response_created("resp-1"),
                ev_assistant_message("msg-1", "initial turn"),
                ev_completed("resp-1"),
            ]),
            sse(vec![
                ev_response_created("resp-2"),
                ev_assistant_message("msg-2", "recovery-trigger turn"),
                ev_completed("resp-2"),
            ]),
            sse(vec![
                ev_response_created("resp-3"),
                ev_assistant_message("msg-3", "recovered follow-up turn"),
                ev_completed("resp-3"),
            ]),
        ],
    )
    .await;

    let mut builder = search_capable_apps_builder(apps_server.chatgpt_base_url.clone())
        .with_config(move |config| {
            config.permissions.approval_policy = Constrained::allow_any(AskForApproval::Never);
            config
                .permissions
                .set_permission_profile(PermissionProfile::Disabled)
                .expect("test config should allow disabled permissions");
            config
                .features
                .enable(Feature::CodeModeOnly)
                .expect("test config should allow feature update");
            config.code_mode.direct_only_tool_namespaces =
                vec![SEARCH_CALENDAR_NAMESPACE.to_string()];
        });
    let test = builder.build(&server).await?;
    wait_for_mcp_server(&test.codex, CODEX_APPS_MCP_SERVER_NAME).await?;
    test.submit_turn("use Calendar before refreshing MCP")
        .await?;

    let initial_request = response.requests()[0].body_json();
    assert!(
        namespace_child_tool(
            &initial_request,
            SEARCH_CALENDAR_NAMESPACE,
            SEARCH_CALENDAR_CREATE_TOOL,
        )
        .is_some(),
        "Calendar should be available before the MCP refresh: {initial_request}"
    );

    tokio::fs::remove_dir_all(test.codex_home_path().join("cache/codex_apps_tools")).await?;
    startup_control.fail_next_initialize_attempts(/*attempts*/ 1);
    test.codex.submit(Op::RefreshMcpServers).await?;
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "use Calendar after transient Apps startup failures".into(),
            text_elements: Vec::new(),
        }]))
        .await?;
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut turn_complete = false;
        let mut apps_ready = false;
        while !turn_complete || !apps_ready {
            let event = test
                .codex
                .next_event()
                .await
                .expect("event stream should stay open");
            match event.msg {
                EventMsg::TurnComplete(_) => turn_complete = true,
                EventMsg::McpStartupUpdate(update)
                    if update.server == CODEX_APPS_MCP_SERVER_NAME
                        && matches!(
                            update.status,
                            codex_protocol::protocol::McpStartupStatus::Ready
                        ) =>
                {
                    apps_ready = true;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("background Apps reconnect should complete");
    test.submit_turn("use Calendar after background Apps recovery")
        .await?;

    let requests = response.requests();
    assert_eq!(requests.len(), 3);
    let recovered_request = requests[2].body_json();
    assert!(
        namespace_child_tool(
            &recovered_request,
            SEARCH_CALENDAR_NAMESPACE,
            SEARCH_CALENDAR_CREATE_TOOL,
        )
        .is_some(),
        "Calendar should recover on the follow-up turn: {recovered_request}",
    );
    assert_eq!(startup_control.initialize_attempts(), 3);

    Ok(())
}
