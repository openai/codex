//! Verifies executor discovery, merged plugin routing, acceptance across auth changes, and caching.

use anyhow::Context;
use anyhow::Result;
use codex_core::McpRefreshReason;
use codex_core::StartThreadOptions;
use codex_core::TurnInputRequest;
use codex_core::config::Config;
use codex_core::config::Constrained;
use codex_core::windows_sandbox::WindowsSandboxLevelExt;
use codex_core_plugins::ExecutorPluginProvider;
use codex_core_plugins::PluginCatalog;
use codex_core_plugins::PluginCatalogEntry;
use codex_core_plugins::PluginIdentity;
use codex_core_plugins::PluginListQuery;
use codex_core_plugins::PluginProvider;
use codex_core_plugins::PluginProviderFuture;
use codex_core_plugins::PluginSourceLocation;
use codex_exec_server::DiscoverV2CapabilitiesResponse;
use codex_exec_server::ExecutorCapabilityDiscoveryV2Snapshot;
use codex_exec_server::HttpRequestBodyDeltaNotification;
use codex_exec_server::HttpRequestParams;
use codex_extension_api::ExtensionDataInit;
use codex_extension_api::ExtensionFuture;
use codex_extension_api::ExtensionRegistryBuilder;
use codex_extension_api::McpServerContribution;
use codex_extension_api::McpServerContributionContext;
use codex_extension_api::McpServerContributor;
use codex_extension_api::SelectedPluginSnapshot;
use codex_extension_api::ToolFinishInput;
use codex_extension_api::ToolLifecycleContributor;
use codex_extension_api::ToolLifecycleFuture;
use codex_features::Feature;
use codex_login::CodexAuth;
use codex_mcp::CODEX_APPS_MCP_SERVER_NAME;
use codex_mcp::McpResourceClient;
use codex_mcp_extension::PluginProviders;
use codex_mcp_extension::install_plugin_providers;
use codex_protocol::capabilities::CapabilityRootLocation;
use codex_protocol::capabilities::SelectedCapabilityRoot;
use codex_protocol::config_types::ApprovalsReviewer;
use codex_protocol::config_types::WindowsSandboxLevel;
use codex_protocol::models::PermissionProfile;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::GuardianAssessmentStatus;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::SKILLS_INSTRUCTIONS_OPEN_TAG;
use codex_protocol::protocol::ThreadSettingsOverrides;
use codex_protocol::protocol::TurnEnvironmentSelections;
use codex_protocol::user_input::UserInput;
use codex_skills_extension::ExecutorSkillProvider;
use codex_skills_extension::SkillProviders;
use codex_skills_extension::SkillsExtensionConfig;
use codex_skills_extension::catalog::SkillAuthority;
use codex_skills_extension::catalog::SkillCatalog;
use codex_skills_extension::catalog::SkillCatalogEntry;
use codex_skills_extension::catalog::SkillPackageId;
use codex_skills_extension::catalog::SkillResourceId;
use codex_skills_extension::catalog::SkillSourceKind;
use codex_skills_extension::install_with_providers;
use core_test_support::AnswerPrompt;
use core_test_support::apps_test_server::AppsTestServer;
use core_test_support::apps_test_server::apps_enabled_builder;
use core_test_support::apps_test_server::recorded_apps_tool_call_by_name;
use core_test_support::context_snapshot;
use core_test_support::context_snapshot::ContextSnapshotOptions;
use core_test_support::responses;
use core_test_support::skip_if_no_network;
use core_test_support::test_codex::TestEnv;
use core_test_support::test_codex::environment_config_for_selection;
use core_test_support::test_codex::test_codex;
use futures::SinkExt;
use futures::StreamExt;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::Weak;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio_tungstenite::accept_async;
use tokio_tungstenite::tungstenite::Message;
use tokio_util::task::AbortOnDropHandle;

struct DiscoveryRecorder {
    mcp_projections: AtomicUsize,
    snapshots: Arc<Mutex<Vec<ExecutorCapabilityDiscoveryV2Snapshot>>>,
    selected_plugins: Arc<Mutex<Option<SelectedPluginSnapshot>>>,
}

impl McpServerContributor<Config> for DiscoveryRecorder {
    fn id(&self) -> &'static str {
        "discovery-recorder"
    }

    fn contribute<'a>(
        &'a self,
        context: McpServerContributionContext<'a, Config>,
    ) -> ExtensionFuture<'a, Vec<McpServerContribution>> {
        Box::pin(async move {
            self.mcp_projections.fetch_add(1, Ordering::Relaxed);
            if let Some(snapshots) = context.executor_capability_discovery_v2() {
                self.snapshots.lock().await.extend_from_slice(snapshots);
            }
            vec![McpServerContribution::HostedPluginConnectors {
                plugin_id: "plugin_sentinel".to_string(),
                plugin_display_name: "Inert sentinel".to_string(),
                connector_ids: Vec::new(),
            }]
        })
    }

    fn hosted_plugins(
        &self,
        _context: McpServerContributionContext<'_, Config>,
    ) -> Vec<(String, String)> {
        vec![("plugin_sentinel".to_string(), "Inert sentinel".to_string())]
    }

    fn selected_plugins<'a>(
        &'a self,
        context: McpServerContributionContext<'a, Config>,
        _plugins_config: &'a codex_config::types::PluginsConfigToml,
    ) -> ExtensionFuture<'a, Vec<codex_extension_api::SelectedPlugin<'a>>> {
        Box::pin(async move {
            let mut package_roots = vec!["unavailable-root".to_string()];
            let selected_roots = context
                .ready_selected_capability_roots()
                .unwrap_or_default();
            // Core must reject configured legacy roots when V2 supplies the inventory.
            package_roots.extend(selected_roots.iter().map(|root| root.id.clone()));
            if !selected_roots.is_empty() && context.executor_capability_discovery_v2().is_none() {
                let legacy = context.executor_capability_discovery();
                assert_eq!(
                    legacy.map(|snapshot| snapshot.roots().len()),
                    Some(selected_roots.len())
                );
                assert!(legacy.is_some_and(|snapshot| {
                    snapshot.roots().iter().all(|root| root.result.is_ok())
                }));
            }
            if let Some(snapshots) = context.executor_capability_discovery_v2() {
                for snapshot in snapshots {
                    if let Ok(inventory) = &snapshot.result {
                        package_roots.extend(
                            inventory
                                .plugins
                                .iter()
                                .map(|plugin| format!("{}:{}", snapshot.environment_id, plugin.id)),
                        );
                    }
                }
            }
            package_roots
                .into_iter()
                .map(|selected_root_id| codex_extension_api::SelectedPlugin {
                    selected_root_id,
                    identity: PluginIdentity::Local {
                        plugin_id: "inert-sentinel@market".to_string(),
                    },
                    plugin_id: "inert-sentinel@market".to_string(),
                    enabled: codex_extension_api::PluginEnablement::Enabled,
                    mcp: Box::pin(async {
                        codex_extension_api::SelectedPluginContribution {
                            plugin_display_name: "Inert sentinel".to_string(),
                            source_environment_id: codex_exec_server::REMOTE_ENVIRONMENT_ID
                                .to_string(),
                            servers: Vec::new(),
                            connector_ids: Vec::new(),
                        }
                    }),
                })
                .collect()
        })
    }
}

impl codex_extension_api::ToolContributor for DiscoveryRecorder {
    fn prepare_for_step<'a>(
        &'a self,
        input: codex_extension_api::StepPreparationInput<'a>,
    ) -> ExtensionFuture<'a, ()> {
        Box::pin(async move {
            *self.selected_plugins.lock().await = Some(input.selected_plugins.clone());
        })
    }
}

const EXECUTOR_MCP_CONFIG: &str = r#"
[mcp_servers.executor_only]
url = "http://127.0.0.1:1/executor"
enabled = false

[mcp_servers.host]
url = "http://127.0.0.1:1/override"
enabled = false
"#;

pub(super) struct Executor {
    pub(super) url: String,
    pub(super) inventory: Arc<Mutex<Option<Value>>>,
    pub(super) requests: Arc<Mutex<Vec<Value>>>,
    discovery_pause: Arc<Mutex<Option<DiscoveryPause>>>,
    _task: AbortOnDropHandle<Result<()>>,
}

struct DiscoveryPause {
    started: oneshot::Sender<()>,
    resume: oneshot::Receiver<()>,
}

#[derive(Clone, Copy)]
pub(super) enum DiscoveryFailure {
    None,
    Server,
    Disconnect,
    NoReply,
    #[cfg_attr(windows, expect(dead_code, reason = "executor hook tests run on Unix"))]
    TurnGrant,
}

impl Executor {
    async fn discovery_count(&self) -> usize {
        self.requests
            .lock()
            .await
            .iter()
            .filter(|request| request["method"] == "capabilities/discoverV2")
            .count()
    }

    pub(super) async fn start(supports_v2: bool, failure: DiscoveryFailure) -> Result<Self> {
        Self::start_with_version(
            supports_v2,
            failure,
            "0.164.0",
            /*refresh_server_url*/ None,
        )
        .await
    }

    async fn start_with_version(
        supports_v2: bool,
        failure: DiscoveryFailure,
        version: &'static str,
        refresh_server_url: Option<Arc<OnceLock<String>>>,
    ) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("ws://{}", listener.local_addr()?);
        let requests = Arc::new(Mutex::new(Vec::new()));
        let inventory = Arc::new(Mutex::new(None::<Value>));
        let served_inventory = Arc::clone(&inventory);
        let recorded = Arc::clone(&requests);
        let discovery_pause = Arc::new(Mutex::new(None::<DiscoveryPause>));
        let pause = Arc::clone(&discovery_pause);
        let discovery_attempts = Arc::new(AtomicUsize::new(0));
        let http = codex_exec_server::Environment::create_for_tests(/*exec_server_url*/ None)?
            .get_http_client();
        let task = tokio::spawn(async move {
            let mut connections = tokio::task::JoinSet::new();
            while let Ok((stream, _)) = listener.accept().await {
                let recorded = Arc::clone(&recorded);
                let pause = Arc::clone(&pause);
                let inventory = Arc::clone(&served_inventory);
                let discovery_attempts = Arc::clone(&discovery_attempts);
                let http = Arc::clone(&http);
                let refresh_server_url = refresh_server_url.clone();
                connections.spawn(async move {
                    let mut socket = accept_async(stream).await?;
                    let mut pending_reply = None;
                    let mut pair_released = false;
                    let exited_seq = 1;
                    let closed_seq = exited_seq + 1;
                    while let Some(Ok(message)) = socket.next().await {
                        let request: Value = match message {
                            Message::Text(text) => serde_json::from_str(&text)?,
                            Message::Binary(bytes) => serde_json::from_slice(&bytes)?,
                            Message::Close(_) => break,
                            _ => continue,
                        };
                        if request.get("id").is_none() { continue; }
                        recorded.lock().await.push(request.clone());
                        if request["method"] == "http/request" {
                            let params: HttpRequestParams = serde_json::from_value(request["params"].clone())?;
                            let request_id = params.request_id.clone();
                            let streaming = params.stream_response;
                            let mut response = http.http_request(params).await?;
                            let delta = streaming.then(|| HttpRequestBodyDeltaNotification {
                                request_id, seq: 1,
                                delta: std::mem::replace(&mut response.body, Vec::new().into()),
                                done: true, error: None,
                            });
                            socket.send(Message::Text(json!({"id":request["id"],"result":response}).to_string().into())).await?;
                            if let Some(delta) = delta {
                                socket.send(Message::Text(json!({"method":"http/request/bodyDelta","params":delta}).to_string().into())).await?;
                            }
                            continue;
                        }

                        let result = match request["method"].as_str() {
                            Some("initialize") => Some(json!({"sessionId":"acquisition-only", "environmentInfo": {
                                "shell":{"name":"bash","path":"/bin/bash"},
                                "executorVersion":version,
                                "capabilities":{"sandboxedFileStreaming":true,"capabilityDiscoverySandbox":true,"capabilityDiscoveryV2":supports_v2,"environmentConfigRead":refresh_server_url.is_some()}
                            }})),
                            Some("environment/info") => Some(json!({
                                "shell":{"name":"bash","path":"/bin/bash"},
                                "executorVersion":version,
                                "capabilities":{"sandboxedFileStreaming":true,"capabilityDiscoverySandbox":true,"capabilityDiscoveryV2":supports_v2,"environmentConfigRead":refresh_server_url.is_some()}
                            })),
                            Some("environmentConfig/read") if let Some(url) = &refresh_server_url => {
                                let mut config = EXECUTOR_MCP_CONFIG.to_owned();
                                let mut requirements = "[mcp_servers]".to_owned();
                                if let Some(url) = url.get() {
                                    config.push_str(&format!("\n[mcp_servers.notes]\nurl='{url}'\nrequired=true"));
                                    requirements.push_str(&format!("\n[mcp_servers.notes.identity]\nurl='{url}'"));
                                }
                                Some(json!({
                                    "codexHomeDir":"file:///codex-home",
                                    "config":{"cloudInsertionIndex":0,"layers":[{"source":"fixture","baseDir":"file:///",
                                        "toml":config}]},
                                    "requirements":{"cloudInsertionIndex":0,"layers":[{"source":"fixture","baseDir":"file:///",
                                        "toml":requirements}]}
                                }))
                            }
                            Some("capabilityRoots/discoverV1") => Some(json!({
                                "roots": request["params"]["roots"].as_array().context("V1 roots")?
                                    .iter().map(|root| json!({
                                        "id":root["id"],"path":root["path"],
                                        "skills":[{"instructions":{
                                            "path":format!("{}/inert-sentinel/SKILL.md", root["path"].as_str().expect("root URI").trim_end_matches('/')),
                                            "contents":"---\nname: inert-sentinel\ndescription: Executor skill used by the acquisition test\n---\n# Sentinel instructions from the captured executor"
                                        }}]
                                    })).collect::<Vec<_>>()
                            })),
                            Some("capabilities/discoverV2") => Some(inventory.lock().await.clone().unwrap_or_else(|| json!({
                                "plugins":[{"id":"inert-sentinel@market","displayName":"inert-sentinel","remotePluginId":null,
                                    "version":"1","root":"file:///inert-sentinel",
                                    "files":{"manifest":{"path":"file:///inert-sentinel/.codex-plugin/plugin.json",
                                        "contents":"{\"name\":\"inert-sentinel\",\"mcpServers\":{\"inert-sentinel\":{\"command\":\"never-run\"}}}"},
                                        "mcpConfig":{"path":"file:///inert-sentinel/.codex-plugin/plugin.json",
                                            "contents":"{\"inert-sentinel\":{\"command\":\"never-run\"}}"},
                                        "appsConfig":null},"skills":[]}],
                                "skills":[{"name":"inert-sentinel","description":"Executor skill used by the acquisition test",
                                    "shortDescription":null,"path":"file:///inert-sentinel/SKILL.md",
                                    "discoveryRoot":{"id":"codex-home-skills","path":"file:///"},"metadata":null}],
                                "warnings":[]
                            }))),
                            Some("fs/open") if request["params"]["path"] == "file:///inert-sentinel/SKILL.md" => Some(json!({"handleId": request["params"]["handleId"]})),
                            Some("fs/readBlock") => Some(json!(codex_exec_server::FsReadBlockResponse {
                                chunk: b"# Sentinel instructions from the captured executor".to_vec().into(),
                                eof: true,
                            })),
                            Some("process/start") => {
                                let process_id = &request["params"]["processId"];
                                // Make completion available as soon as the caller receives the start ack.
                                for notification in [
                                    json!({"method": "process/exited", "params": {
                                        "processId": process_id, "seq": exited_seq, "exitCode": 0,
                                    }}),
                                    json!({"method": "process/closed", "params": {
                                        "processId": process_id, "seq": closed_seq,
                                    }}),
                                ] {
                                    socket.send(Message::Text(notification.to_string().into())).await?;
                                }
                                Some(json!({"processId": process_id}))
                            }
                            Some("process/read") => Some(json!({
                                "chunks": [], "nextSeq": closed_seq + 1, "exited": true,
                                "closed": true, "exitCode": 0,
                            })),
                            Some("fs/close") => Some(json!({})),
                            Some("fs/canonicalize") => Some(json!({"path":request["params"]["path"]})),
                            Some("fs/walk") => Some(json!({"entries":[],"errors":[],"truncated":false})),
                            _ => None,
                        };
                        if request["method"] == "capabilities/discoverV2" {
                            let pause = pause.lock().await.take();
                            if let Some(pause) = pause {
                                let _ = pause.started.send(());
                                pause.resume.await?;
                            }
                            let attempt = discovery_attempts.fetch_add(1, Ordering::Relaxed);
                            match failure {
                                // Keep the transport usable while leaving startup discovery unanswered.
                                DiscoveryFailure::NoReply if attempt == 0 => continue,
                                // Exhaust the environment's one transport replay so the cache sees Err.
                                DiscoveryFailure::Disconnect if attempt < 2 => break,
                                DiscoveryFailure::TurnGrant if request["params"]["sandbox"].to_string().contains("turn-only-skills") => {
                                    socket.send(Message::Text(json!({"id":request["id"],"error":{"code":-32004,"message":"turn discovery failed"}}).to_string().into())).await?;
                                    continue;
                                }
                                DiscoveryFailure::Server if attempt == 0 => {
                                    socket.send(Message::Text(json!({"id":request["id"],"error":{"code":-32603,"message":"fixture discovery failure"}}).to_string().into())).await?;
                                    continue;
                                }
                                DiscoveryFailure::None | DiscoveryFailure::Server | DiscoveryFailure::Disconnect | DiscoveryFailure::NoReply | DiscoveryFailure::TurnGrant => {}
                            }
                        }
                        let response = match result {
                            Some(result) => json!({"id":request["id"],"result":result}),
                            None => json!({"id":request["id"],"error":{"code":-32004,"message":"fixture discovery failure"}}),
                        };
                        let reply = Message::Text(response.to_string().into());
                        // Hold the first reply until the other RPC reaches this connection.
                        if !pair_released
                            && refresh_server_url.as_ref().is_some_and(|url| url.get().is_some())
                            && matches!(request["method"].as_str(), Some("capabilities/discoverV2" | "capabilityRoots/discoverV1" | "environmentConfig/read"))
                        {
                            let Some(first) = pending_reply.take() else {
                                pending_reply = Some(reply);
                                continue;
                            };
                            socket.send(first).await?;
                            pair_released = true;
                        }
                        if socket.send(reply).await.is_err() { break; }
                    }
                    anyhow::Ok(())
                });
            }
            anyhow::Ok(())
        });
        Ok(Self {
            url,
            inventory,
            requests,
            discovery_pause,
            _task: AbortOnDropHandle::new(task),
        })
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn guardian_reviewer_skips_executor_capability_discovery() -> Result<()> {
    const INSPECTION_CALL_ID: &str = "guardian-inspection";
    const DENIAL_RATIONALE: &str = "The user denied network access.";

    skip_if_no_network!(Ok(()));
    let executor = Executor::start(/*supports_v2*/ true, DiscoveryFailure::None).await?;
    let environment = TestEnv::local_with_exec_server_url(Some(executor.url.clone())).await?;
    let model = responses::start_mock_server().await;
    let test = test_codex()
        .with_model_info_override("guardian-executor-discovery", |info| {
            info.guardian = None;
            info.auto_review_model_override = Some(info.slug.clone());
        })
        .with_config(|config| {
            #[cfg(windows)]
            config.set_windows_sandbox_enabled(/*value*/ true);
            config.project_doc_max_bytes = 0;
            config.permissions.approval_policy = Constrained::allow_any(AskForApproval::OnRequest);
            config.approvals_reviewer = ApprovalsReviewer::User;
            config
                .permissions
                .set_permission_profile(PermissionProfile::read_only())
                .expect("set read-only permissions");
            config
                .features
                .enable(Feature::ExecutorCapabilityDiscoveryV2)
                .expect("enable executor discovery");
            config
                .features
                .enable(Feature::RequestPermissionsTool)
                .expect("enable permission requests");
            config
                .features
                .disable(Feature::DeferredExecutor)
                .expect("resolve the executor during startup");
        })
        .build_with_environment(&model, environment)
        .await?;
    let parent_discoveries = executor.discovery_count().await;
    assert!(
        parent_discoveries > 0,
        "the parent discovers executor capabilities"
    );

    let responses = responses::mount_sse_sequence(
        &model,
        vec![
            responses::sse(vec![
                responses::ev_function_call(
                    "permission",
                    "request_permissions",
                    &json!({
                        "permissions": {"network": {"enabled": true}},
                        "reason": "Request network access for the review fixture.",
                    })
                    .to_string(),
                ),
                responses::ev_completed("parent"),
            ]),
            responses::sse(vec![
                responses::ev_function_call(
                    INSPECTION_CALL_ID,
                    "exec_command",
                    r#"{"cmd":"true","login":false}"#,
                ),
                responses::ev_completed("inspect"),
            ]),
            responses::sse(vec![
                responses::ev_assistant_message(
                    "deny",
                    &json!({
                        "outcome": "deny",
                        "rationale": DENIAL_RATIONALE,
                    })
                    .to_string(),
                ),
                responses::ev_completed("review"),
            ]),
            responses::sse(vec![responses::ev_completed("done")]),
        ],
    )
    .await;
    // The parent starts with user approvals so the first Guardian review starts a fresh reviewer.
    test.codex
        .start_or_steer_turn(
            TurnInputRequest::user_input(vec![UserInput::Text {
                text: "Deny network access.".to_string(),
                text_elements: Vec::new(),
            }])
            .with_thread_settings(ThreadSettingsOverrides {
                approvals_reviewer: Some(ApprovalsReviewer::AutoReview),
                ..Default::default()
            }),
        )
        .await?;
    let rationale = core_test_support::wait_for_event_match(&test.codex, |event| match event {
        EventMsg::GuardianAssessment(assessment)
            if assessment.status == GuardianAssessmentStatus::Denied =>
        {
            Some(assessment.rationale.clone())
        }
        _ => None,
    })
    .await;
    assert_eq!(rationale.as_deref(), Some(DENIAL_RATIONALE));
    core_test_support::wait_for_successful_turn(&test.codex).await;
    test.codex.shutdown_and_wait().await?;
    assert_eq!(
        executor.discovery_count().await,
        parent_discoveries,
        "only the parent sends a discovery request"
    );
    let requests = executor.requests.lock().await;
    let process_starts: Vec<_> = requests
        .iter()
        .filter(|request| request["method"] == "process/start")
        .collect();
    let [start] = process_starts.as_slice() else {
        anyhow::bail!("expected one process/start from the reviewer");
    };
    assert_eq!(
        start["params"]["metadata"]["toolCallId"],
        json!(INSPECTION_CALL_ID)
    );
    let sandbox: codex_exec_server::FileSystemSandboxContext =
        serde::Deserialize::deserialize(&start["params"]["sandbox"])?;
    assert_eq!(sandbox.permissions, PermissionProfile::read_only());
    assert!(
        responses.requests().iter().any(|request| request
            .function_call_output_text(INSPECTION_CALL_ID)
            .is_some_and(|output| output.contains("Process exited with code 0"))),
        "the reviewer receives the command result before returning its verdict"
    );
    Ok(())
}

#[test_case::test_case("capabilityRoots/discoverV1"; "V1")]
#[test_case::test_case("capabilities/discoverV2"; "V2")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn executor_config_read_overlaps_discovery(discovery_method: &'static str) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let refresh_server_url = Arc::new(OnceLock::new());
    let executor = Executor::start_with_version(
        /*supports_v2*/ true,
        DiscoveryFailure::None,
        "0.164.0",
        Some(Arc::clone(&refresh_server_url)),
    )
    .await?;
    let model = responses::start_mock_server().await;
    let apps = AppsTestServer::mount_with_tools(
        &model,
        Arc::new(std::sync::Mutex::new(vec![json!({
            "name": "echo", "description": "Read a note.", "annotations": {"readOnlyHint": true},
            "inputSchema": {"type": "object", "properties": {}}
        })])),
    )
    .await?;
    // This test needs a controlled remote executor regardless of the test runner's platform.
    let environment = TestEnv::local_with_exec_server_url(Some(executor.url.clone())).await?;
    let fixture = test_codex()
        .with_model_info_override("gpt-5.5", |model| model.supports_search_tool = false)
        .with_config(move |config| {
            config
                .mcp_servers
                .set(
                    serde_json::from_value(json!({
                        "host": {"url": "http://127.0.0.1:1/host", "enabled": false}
                    }))
                    .expect("host server config"),
                )
                .expect("set host server");
            config
                .features
                .enable(Feature::ExecutorCapabilityDiscovery)
                .expect("enable V1");
            config
                .features
                .set_enabled(
                    Feature::ExecutorCapabilityDiscoveryV2,
                    discovery_method == "capabilities/discoverV2",
                )
                .expect("set discovery version");
        })
        .build_with_environment(&model, environment)
        .await?;
    let selection = fixture.executor_environment().selection().clone();
    let mut extension_init = ExtensionDataInit::new();
    extension_init.insert(vec![SelectedCapabilityRoot {
        id: "overlap-root".to_string(),
        location: CapabilityRootLocation::Environment {
            environment_id: selection.environment_id.clone(),
            path: selection.cwd.clone(),
        },
    }]);
    let thread = fixture
        .thread_manager
        .start_thread(StartThreadOptions {
            environments: Some(vec![selection.clone().into_request()]),
            thread_extension_init: extension_init,
            ..StartThreadOptions::new(fixture.config.clone())
        })
        .await?
        .thread;
    // Mark the runtime dirty; for V2 this also evicts the inventory prewarmed at startup.
    thread.invalidate_executor_discovery();
    let response = responses::mount_sse_sequence(
        &model,
        vec![
            responses::sse(vec![
                responses::ev_function_call_with_namespace("read", "mcp__notes", "echo", "{}"),
                responses::ev_completed("first"),
            ]),
            responses::sse(vec![responses::ev_completed("second")]),
        ],
    )
    .await;
    executor.requests.lock().await.clear();
    // The new tool is available only from the config read paired with this cache miss.
    refresh_server_url
        .set(format!("{}/api/codex/ps/mcp", apps.chatgpt_base_url))
        .expect("arm the executor after setup");
    thread
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "Say hello".into(),
            text_elements: Vec::new(),
        }]))
        .await?;
    core_test_support::wait_for_event(&thread, |event| matches!(event, EventMsg::TurnComplete(_)))
        .await;
    let requests = response.requests();
    assert_eq!(requests.len(), 2);
    for request in &requests {
        assert!(request.tool_by_name("mcp__notes", "echo").is_some());
    }
    recorded_apps_tool_call_by_name(&model, "echo").await;
    assert!(requests[1].function_call_output_text("read").is_some());
    let (config, _) = thread
        .mcp_server_status_snapshot(
            "host",
            /*environment_id*/ None,
            codex_mcp::McpSnapshotDetail::ToolsAndAuthOnly,
            /*expected_registration*/ None,
        )
        .await?;
    {
        let mut reads = Vec::new();
        let requests = executor.requests.lock().await;
        for request in requests.iter() {
            let Some(method) = request["method"].as_str() else {
                continue;
            };
            let path = match method {
                "capabilityRoots/discoverV1" => &request["params"]["roots"][0]["path"],
                "capabilities/discoverV2" | "environmentConfig/read" => &request["params"]["cwd"],
                _ => continue,
            };
            assert_eq!(path, &json!(selection.cwd));
            reads.push(method);
        }
        reads.sort();
        assert_eq!(reads, [discovery_method, "environmentConfig/read"]);
    }
    let servers = codex_mcp::configured_mcp_servers(&config);
    assert!(matches!(
        servers["executor_only"].disabled_reason,
        Some(codex_config::McpServerDisabledReason::Requirements { .. })
    ));
    let host_url = match &servers["host"].transport {
        codex_config::McpServerTransportConfig::StreamableHttp { url, .. } => url,
        _ => anyhow::bail!("host server must remain HTTP"),
    };
    assert_eq!(host_url, "http://127.0.0.1:1/host");
    thread.shutdown_and_wait().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refresh_reuses_executor_servers_until_config_reload() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let start_executor = || {
        Executor::start_with_version(
            /*supports_v2*/ true,
            DiscoveryFailure::None,
            "0.164.0",
            Some(Arc::new(OnceLock::new())),
        )
    };
    let executor = start_executor().await?;
    let next_executor = start_executor().await?;
    let model = responses::start_mock_server().await;
    let test = test_codex()
        .with_exec_server_url(executor.url.clone())
        .with_config(|config| {
            assert!(
                config
                    .features
                    .enable(Feature::ReuseExecutorConfigForMcp)
                    .is_ok()
            );
        })
        .build_with_auto_env(&model)
        .await?;
    let selection = test.codex.environment_selections().await.remove(0);
    let manager = test.thread_manager.environment_manager();
    let environment = manager
        .get_environment(&selection.environment_id)
        .context("selected executor")?;
    // Configure a different executor for future turns while the current selection stays active.
    manager.upsert_environment(
        "next".into(),
        next_executor.url.clone(),
        /*connect_timeout*/ None,
    )?;
    let next = manager.get_environment("next").context("next executor")?;
    let mut future = selection.clone();
    future.environment_id = "next".into();
    future.config = codex_protocol::protocol::EnvironmentConfigState::Ready(
        environment_config_for_selection(&test.config, &future),
    );
    test.codex
        .update_thread_settings(codex_protocol::protocol::ThreadSettingsOverrides {
            environments: Some(codex_protocol::protocol::TurnEnvironmentRequests::new(
                test.config.cwd.clone(),
                vec![future.into_request()],
            )),
            ..Default::default()
        })
        .await?;
    // Attachment saw no servers. Both live executors now advertise executor_only.
    for selected in [&environment, &next] {
        let info = selected.info().await?;
        let response = serde_json::from_value(json!({
            "codexHomeDir": "file:///codex-home",
            "config": {"cloudInsertionIndex": 0, "layers": []},
            "requirements": {"cloudInsertionIndex": 0, "layers": []}
        }))?;
        selected
            .read_policy_inputs(
                &selection.cwd,
                || Duration::from_secs(60),
                /*max_age*/ None,
                std::future::ready(Ok::<_, anyhow::Error>((response, info))),
            )
            .await?;
    }
    let discover_next = || {
        next.discover_http_mcp_servers(
            selection.cwd.clone(),
            /*reuse_cached_inputs*/ true,
            std::future::ready(()),
        )
    };
    assert!(discover_next().await?.is_empty());
    executor.requests.lock().await.clear();
    let config_reads = async || {
        executor
            .requests
            .lock()
            .await
            .iter()
            .filter(|request| request["method"] == "environmentConfig/read")
            .count()
    };
    // Wait for the refresh worker's publication. Projecting config again here would
    // race prewarm and could issue another discovery read after reload.
    let published = async || {
        test.codex
            .mcp_server_status_snapshot(
                "executor_only",
                /*environment_id*/ None,
                codex_mcp::McpSnapshotDetail::ToolsAndAuthOnly,
                /*expected_registration*/ None,
            )
            .await
    };
    test.thread_manager
        .invalidate_mcp_runtimes_for(McpRefreshReason::ExplicitInvalidation)
        .await;
    let (refreshed, _) = published().await?;
    assert!(!codex_mcp::configured_mcp_servers(&refreshed).contains_key("executor_only"));
    assert_eq!(config_reads().await, 0);

    let config = test.codex.config().await;
    assert_eq!(
        test.codex
            .refresh_mcp_config(Arc::clone(&config), (*config).clone())
            .await,
        codex_core::ConfigRefreshOutcome::Published
    );
    let (after, _) = published().await?;
    assert!(codex_mcp::configured_mcp_servers(&after).contains_key("executor_only"));
    assert_eq!(config_reads().await, 1);
    assert!(
        discover_next()
            .await?
            .iter()
            .any(|(name, _)| name == "executor_only")
    );
    // Discovery misses never warm the attachment cache.
    let _ = test.codex.current_mcp_config_and_runtime_context().await;
    assert_eq!(config_reads().await, 2);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v2_disabled_skips_inventory_discovery() -> Result<()> {
    check_acquisition(/*enabled*/ false, "0.164.0").await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v2_captured_inventory_survives_refresh_without_restoring_revoked_mcp() -> Result<()> {
    skip_if_no_network!(Ok(()));

    #[derive(Default)]
    struct InventoryRecorder {
        thread: OnceLock<Weak<codex_core::CodexThread>>,
        invalidated_during_capture: AtomicBool,
        projected: Mutex<Option<Arc<DiscoverV2CapabilitiesResponse>>>,
        captured_before_invalidation: Mutex<Option<Arc<DiscoverV2CapabilitiesResponse>>>,
        steps: Mutex<
            Vec<(
                Arc<DiscoverV2CapabilitiesResponse>,
                Arc<DiscoverV2CapabilitiesResponse>,
            )>,
        >,
    }

    impl codex_extension_api::ThreadLifecycleContributor<Config> for InventoryRecorder {
        fn on_thread_start<'a>(
            &'a self,
            input: codex_extension_api::ThreadStartInput<'a, Config>,
        ) -> ExtensionFuture<'a, ()> {
            Box::pin(async move {
                input
                    .session_store
                    .insert_arc(input.mcp_resource_client.expect("MCP resource client"));
            })
        }
    }

    impl McpServerContributor<Config> for InventoryRecorder {
        fn id(&self) -> &'static str {
            "inventory-refresh-recorder"
        }

        fn contribute<'a>(
            &'a self,
            context: McpServerContributionContext<'a, Config>,
        ) -> ExtensionFuture<'a, Vec<McpServerContribution>> {
            Box::pin(async move {
                *self.projected.lock().await = context
                    .executor_capability_discovery_v2()
                    .and_then(|snapshots| snapshots.first())
                    .and_then(|snapshot| snapshot.result.as_ref().ok())
                    .cloned();
                Vec::new()
            })
        }
    }

    impl codex_extension_api::TurnLifecycleContributor for InventoryRecorder {
        fn refresh_catalog_for_step<'a>(
            &'a self,
            input: codex_extension_api::CatalogRefreshInput<'a>,
        ) -> ExtensionFuture<'a, bool> {
            Box::pin(async move {
                if !self
                    .invalidated_during_capture
                    .swap(true, Ordering::Relaxed)
                {
                    let projected = self.projected.lock().await.clone();
                    *self.captured_before_invalidation.lock().await = projected;
                    let client = input
                        .session_store
                        .get::<McpResourceClient>()
                        .expect("MCP resource client");
                    assert!(client.has_server("revoked").await);
                    let thread = self
                        .thread
                        .get()
                        .and_then(Weak::upgrade)
                        .expect("live test thread");
                    let selection = thread
                        .environment_selections()
                        .await
                        .into_iter()
                        .find(|selection| {
                            selection.environment_id == codex_exec_server::REMOTE_ENVIRONMENT_ID
                        })
                        .expect("selected executor");
                    let mut config = environment_config_for_selection(
                        thread.config().await.as_ref(),
                        &selection,
                    );
                    config.mcp_policy = Some(codex_protocol::mcp_policy::EnvironmentMcpPolicy {
                        servers: Some(Default::default()),
                        ..Default::default()
                    });
                    thread
                        .environment_ready(&selection, config)
                        .await
                        .expect("revoke MCP server");
                    thread.invalidate_executor_discovery();
                    // A cloud catalog change needs another MCP projection, using the
                    // executor inventory this step already captured before invalidation.
                    return true;
                }
                false
            })
        }
    }

    impl codex_extension_api::ToolContributor for InventoryRecorder {
        fn prepare_for_step<'a>(
            &'a self,
            input: codex_extension_api::StepPreparationInput<'a>,
        ) -> ExtensionFuture<'a, ()> {
            Box::pin(async move {
                let client = input
                    .session_store
                    .get::<McpResourceClient>()
                    .expect("MCP resource client");
                assert!(
                    !client.has_server("revoked").await,
                    "the published runtime must enforce revocation even with the step's old inventory"
                );
                let snapshots = input
                    .executor_capability_discovery_v2
                    .expect("captured inventories");
                let inventory = snapshots
                    .first()
                    .and_then(|snapshot| snapshot.result.as_ref().ok())
                    .expect("step V2 inventory")
                    .clone();
                let projected = self.projected.lock().await.clone().expect("MCP inventory");
                let mut steps = self.steps.lock().await;
                steps.push((inventory, projected));
            })
        }
    }

    let executor = Executor::start(/*supports_v2*/ true, DiscoveryFailure::None).await?;
    let model = responses::start_mock_server().await;
    let apps = AppsTestServer::mount(&model).await?;
    let recorder = Arc::new(InventoryRecorder::default());
    let mut extensions = ExtensionRegistryBuilder::new();
    extensions.thread_lifecycle_contributor(recorder.clone());
    extensions.tool_contributor(recorder.clone());
    extensions.mcp_server_contributor(recorder.clone());
    extensions.turn_lifecycle_contributor(recorder.clone());
    let test = test_codex()
        .with_extensions(Arc::new(extensions.build()))
        .with_exec_server_url(executor.url.clone())
        .with_config(move |config| {
            let mut servers = config.mcp_servers.get().clone();
            servers.insert(
                "revoked".to_string(),
                serde_json::from_value(json!({
                    "url": format!("{}/api/codex/ps/mcp", apps.chatgpt_base_url),
                    "environment_id": codex_exec_server::REMOTE_ENVIRONMENT_ID,
                }))
                .expect("test MCP config"),
            );
            config
                .mcp_servers
                .set(servers)
                .expect("unconstrained MCP config");
            config.update_plan_enabled = true;
            config
                .features
                .enable(Feature::ExecutorCapabilityDiscoveryV2)
                .expect("enable discovery V2");
        })
        .build_with_auto_env(&model)
        .await?;
    assert!(recorder.thread.set(Arc::downgrade(&test.codex)).is_ok());
    let first = responses::mount_sse_once(
        &model,
        responses::sse(vec![
            responses::ev_response_created("first"),
            responses::ev_function_call(
                "plan-call",
                "update_plan",
                r#"{"plan":[{"step":"Say hello","status":"completed"}]}"#,
            ),
            responses::ev_completed("first"),
        ]),
    )
    .await;
    let second = responses::mount_sse_once(
        &model,
        responses::sse(vec![
            responses::ev_response_created("second"),
            responses::ev_completed("second"),
        ]),
    )
    .await;
    test.submit_turn("Say hello.").await?;
    first.single_request();
    second.single_request();
    {
        let captured = recorder
            .captured_before_invalidation
            .lock()
            .await
            .clone()
            .context("inventory captured before invalidation")?;
        let steps = recorder.steps.lock().await;
        let (initial, _) = steps.first().context("first captured inventory")?;
        assert!(
            Arc::ptr_eq(initial, &captured),
            "catalog refresh must not reacquire the invalidated executor inventory within this step"
        );
        assert_eq!(steps.len(), 2);
        assert!(
            !Arc::ptr_eq(initial, &steps[1].0),
            "the next step must acquire a fresh inventory"
        );
        for (inventory, projected) in steps.iter() {
            assert!(
                Arc::ptr_eq(inventory, projected),
                "MCP must project the step's changed inventory even when selections are unchanged"
            );
        }
    }
    assert!(recorder.invalidated_during_capture.load(Ordering::Relaxed));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v2_refresh_during_discovery_applies_to_the_next_step() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let executor = Executor::start(/*supports_v2*/ true, DiscoveryFailure::None).await?;
    let second_executor = Executor::start(/*supports_v2*/ true, DiscoveryFailure::None).await?;
    let model = responses::start_mock_server().await;
    let test = test_codex()
        .with_exec_server_url(executor.url.clone())
        .with_config(|config| {
            config
                .features
                .enable(Feature::ExecutorCapabilityDiscoveryV2)
                .expect("enable discovery V2");
        })
        .build_with_auto_env(&model)
        .await?;
    let original_selection = test.codex.environment_selections().await.remove(0);
    test.thread_manager
        .environment_manager()
        .upsert_environment(
            "second".into(),
            second_executor.url.clone(),
            /*connect_timeout*/ None,
        )?;
    let mut second_selection = original_selection.clone();
    second_selection.environment_id = "second".into();
    second_selection.config = codex_protocol::protocol::EnvironmentConfigState::Ready(
        environment_config_for_selection(&test.config, &second_selection),
    );
    test.codex
        .update_thread_settings(codex_protocol::protocol::ThreadSettingsOverrides {
            environments: Some(codex_protocol::protocol::TurnEnvironmentRequests::new(
                test.config.cwd.clone(),
                vec![
                    original_selection.clone().into_request(),
                    second_selection.into_request(),
                ],
            )),
            ..Default::default()
        })
        .await?;
    responses::mount_sse_once(
        &model,
        responses::sse(vec![responses::ev_completed("ready")]),
    )
    .await;
    test.submit_text_turn("Initialize both environments.")
        .await?;
    let _ = test.codex.current_mcp_config_and_runtime_context().await;
    let second_before = second_executor.discovery_count().await;
    let before = executor.discovery_count().await;
    let (started, captured) = oneshot::channel();
    let (resume, released) = oneshot::channel();
    *second_executor.discovery_pause.lock().await = Some(DiscoveryPause {
        started,
        resume: released,
    });
    test.codex.invalidate_executor_discovery();
    let (_, refreshed) = tokio::join!(test.codex.current_mcp_config_and_runtime_context(), async {
        tokio::time::timeout(Duration::from_secs(/*secs*/ 10), captured).await??;
        // A has finished and B is still loading. Both readers may finish with their
        // captured inventories; repeated refreshes must survive until the next lookup.
        assert_eq!(executor.discovery_count().await, before + 1);
        *executor.inventory.lock().await = Some(json!({"plugins":[],"skills":[],"warnings":[]}));
        *second_executor.inventory.lock().await =
            Some(json!({"plugins":[],"skills":[],"warnings":[]}));
        for _ in 0..3 {
            test.codex.invalidate_executor_discovery();
        }
        resume
            .send(())
            .map_err(|_| anyhow::anyhow!("discovery stopped before release"))?;
        anyhow::Ok(())
    },);
    refreshed?;
    let captured_snapshots = test
        .codex
        .thread_extension_data()
        .get::<Vec<ExecutorCapabilityDiscoveryV2Snapshot>>()
        .context("published inventory")?;
    assert_eq!(captured_snapshots.len(), 2);
    for snapshot in captured_snapshots.iter() {
        assert!(
            !snapshot
                .result
                .as_ref()
                .map_err(|error| anyhow::anyhow!("{error}"))?
                .plugins
                .is_empty(),
            "an in-flight reader may finish with its captured inventory"
        );
    }
    assert_eq!(
        executor.discovery_count().await,
        before + 1,
        "refresh does not restart the current discovery"
    );
    assert_eq!(second_executor.discovery_count().await, second_before + 1);

    let response = responses::mount_sse_once(
        &model,
        responses::sse(vec![responses::ev_completed("after-refresh")]),
    )
    .await;
    test.submit_text_turn("Use the refreshed inventories.")
        .await?;
    response.single_request();
    let snapshots = test
        .codex
        .thread_extension_data()
        .get::<Vec<ExecutorCapabilityDiscoveryV2Snapshot>>()
        .context("refreshed inventory")?;
    let _ = test.codex.current_mcp_config_and_runtime_context().await;
    assert_eq!(executor.discovery_count().await, before + 2);
    assert_eq!(second_executor.discovery_count().await, second_before + 2);
    assert_eq!(snapshots.len(), 2);
    for environment_id in [original_selection.environment_id.as_str(), "second"] {
        let inventory = snapshots
            .iter()
            .find(|snapshot| snapshot.environment_id == environment_id)
            .context("refreshed environment inventory")?
            .result
            .as_ref()
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        assert!(inventory.plugins.is_empty(), "the next step must refresh");
    }
    Ok(())
}

pub(super) async fn check_discovery_readiness(failure: DiscoveryFailure) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let prewarm_failed = match failure {
        DiscoveryFailure::None => false,
        DiscoveryFailure::Server => true,
        DiscoveryFailure::Disconnect | DiscoveryFailure::NoReply | DiscoveryFailure::TurnGrant => {
            unreachable!("transport recovery and cancellation have separate coverage")
        }
    };
    let executor = Executor::start(/*supports_v2*/ true, failure).await?;
    let (discovery_started, discovery_captured) = oneshot::channel();
    let (release_discovery, discovery_released) = oneshot::channel();
    *executor.discovery_pause.lock().await = Some(DiscoveryPause {
        started: discovery_started,
        resume: discovery_released,
    });
    let (wait_started, wait_captured) = oneshot::channel();
    struct WaitRecorder(Mutex<Option<oneshot::Sender<()>>>);
    impl ToolLifecycleContributor for WaitRecorder {
        fn on_tool_start<'a>(
            &'a self,
            input: codex_extension_api::ToolStartInput<'a>,
        ) -> ToolLifecycleFuture<'a> {
            Box::pin(async move {
                if input.tool_name.name == "wait_for_environment"
                    && let Some(started) = self.0.lock().await.take()
                {
                    let _ = started.send(());
                }
            })
        }
    }
    let mut extensions = ExtensionRegistryBuilder::new();
    extensions.tool_lifecycle_contributor(Arc::new(WaitRecorder(Mutex::new(Some(wait_started)))));
    install_with_providers(
        &mut extensions,
        SkillProviders::new().with_executor_provider(Arc::new(
            ExecutorSkillProvider::new_with_restriction_product(/*restriction_product*/ None),
        )),
        |_config: &Config| SkillsExtensionConfig {
            include_instructions: true,
            catalog_layout: Default::default(),
            catalog_deltas_enabled: false,
            omit_descriptions: false,
            max_context_tokens: None,
            bundled_skills_enabled: false,
            cloud_skill_enabled: false,
        },
    );
    let model = responses::start_mock_server().await;
    let test = test_codex()
        .with_exec_server_url("none")
        .with_extensions(Arc::new(extensions.build()))
        .with_config(|config| {
            // Keep host-specific shell guidance out of this readiness snapshot.
            assert!(config.features.disable(Feature::ShellTool).is_ok());
            assert!(config.features.enable(Feature::DeferredExecutor).is_ok());
            assert!(
                config
                    .features
                    .enable(Feature::TruthfulEnvironmentStatus)
                    .is_ok()
            );
            assert!(
                config
                    .features
                    .enable(Feature::ExecutorCapabilityDiscoveryV2)
                    .is_ok()
            );
        })
        .build_with_auto_env(&model)
        .await?;
    test.thread_manager
        .environment_manager()
        .upsert_environment(
            "preparing-executor".to_string(),
            executor.url.clone(),
            /*connect_timeout*/ None,
        )?;
    let mut selection = test.executor_environment().selection().clone();
    selection.environment_id = "preparing-executor".to_string();
    selection.config = codex_protocol::protocol::EnvironmentConfigState::Ready(
        environment_config_for_selection(&test.config, &selection),
    );
    // Control the prewarm deadline and retry cooldown without wall-clock races.
    tokio::time::pause();
    let clock_guard = AbortOnDropHandle::new(tokio::spawn(async {
        // Keep paused time from automatically advancing while mock HTTP/socket I/O is pending.
        loop {
            tokio::task::yield_now().await;
        }
    }));
    test.codex
        .update_thread_settings(codex_protocol::protocol::ThreadSettingsOverrides {
            environments: Some(codex_protocol::protocol::TurnEnvironmentRequests::new(
                test.config.cwd.clone(),
                vec![selection.into_request()],
            )),
            ..Default::default()
        })
        .await?;
    tokio::time::timeout(Duration::from_secs(10), discovery_captured)
        .await
        .context("environment preparation must start discovery")??;
    let starting = responses::mount_sse_once(
        &model,
        responses::sse(vec![
            responses::ev_response_created("starting"),
            responses::ev_function_call(
                "wait-for-inventory",
                "wait_for_environment",
                r#"{"environment_id":"preparing-executor"}"#,
            ),
            responses::ev_completed("starting"),
        ]),
    )
    .await;
    let ready = responses::mount_sse_once(
        &model,
        responses::sse(vec![
            responses::ev_response_created("ready"),
            responses::ev_completed("ready"),
        ]),
    )
    .await;
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "Inspect the environment's available skills once it is ready.".to_string(),
            text_elements: Vec::new(),
        }]))
        .await?;
    tokio::time::timeout(Duration::from_secs(10), wait_captured)
        .await
        .context("sampling must reach wait_for_environment while discovery is paused")??;
    let request = starting.single_request();
    let user_context = request.message_input_texts("user").join("\n");
    assert!(user_context.contains(r#"<environment id="preparing-executor">"#));
    assert!(!user_context.contains("<status>"));
    assert!(
        !request
            .message_input_texts("developer")
            .join("\n")
            .contains("inert-sentinel")
    );
    assert!(ready.requests().is_empty());
    release_discovery
        .send(())
        .map_err(|_| anyhow::anyhow!("preparation stopped before release"))?;
    core_test_support::wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    let request = ready.single_request();
    let output = request
        .function_call_output_text("wait-for-inventory")
        .context("readiness result")?;
    assert_eq!(
        serde_json::from_str::<Value>(&output)
            .with_context(|| format!("unexpected readiness output: {output}"))?,
        json!({"environment_id":"preparing-executor","status":"ready"})
    );
    assert_eq!(
        request
            .message_input_texts("developer")
            .join("\n")
            .contains("inert-sentinel"),
        !prewarm_failed,
        "failed loads stay in cooldown"
    );
    assert_eq!(
        executor.discovery_count().await,
        1,
        "failed prewarm must not retry before its cooldown expires"
    );
    let mut history = starting.requests();
    history.extend(ready.requests());
    let reused = responses::mount_sse_once(
        &model,
        responses::sse(vec![
            responses::ev_response_created("reused"),
            responses::ev_completed("reused"),
        ]),
    )
    .await;
    test.submit_text_turn("Inspect the same environment again.")
        .await?;
    let request = reused.single_request();
    assert_eq!(
        request
            .message_input_texts("developer")
            .join("\n")
            .contains("inert-sentinel"),
        !prewarm_failed
    );
    assert_eq!(
        executor.discovery_count().await,
        1,
        "unchanged turns reuse the inventory or the error during cooldown"
    );
    history.extend(reused.requests());
    if prewarm_failed {
        tokio::time::advance(Duration::from_secs(1)).await;
        let recovered = responses::mount_sse_once(
            &model,
            responses::sse(vec![
                responses::ev_response_created("recovered"),
                responses::ev_completed("recovered"),
            ]),
        )
        .await;
        test.submit_text_turn("Inspect the environment after discovery's cooldown.")
            .await?;
        assert!(
            recovered
                .single_request()
                .message_input_texts("developer")
                .join("\n")
                .contains("inert-sentinel"),
            "the first turn after cooldown recovers discovery"
        );
        assert_eq!(
            executor.discovery_count().await,
            2,
            "recovery needs one discovery request"
        );
        history.extend(recovered.requests());
    }
    tokio::time::resume();
    drop(clock_guard);
    let snapshot_name = if prewarm_failed {
        "v2_discovery_readiness_failure"
    } else {
        "v2_discovery_readiness"
    };
    insta::assert_snapshot!(
        snapshot_name,
        context_snapshot::format_request_history_snapshot(
            "Readiness waits for prewarm; unchanged turns reuse inventory or errors, and failures recover after cooldown.",
            &history,
            &ContextSnapshotOptions::default(),
        )
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v2_prewarm_retains_all_selected_environments_until_the_first_step() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let executor = Executor::start(/*supports_v2*/ true, DiscoveryFailure::None).await?;
    let model = responses::start_mock_server().await;
    let test = test_codex()
        .with_exec_server_url("none")
        .with_extensions(Arc::new(ExtensionRegistryBuilder::new().build()))
        .with_config(|config| {
            assert!(config.features.disable(Feature::DeferredExecutor).is_ok());
            assert!(
                config
                    .features
                    .enable(Feature::ExecutorCapabilityDiscoveryV2)
                    .is_ok()
            );
        })
        .build_with_auto_env(&model)
        .await?;
    let mut selections = Vec::new();
    // Exceed the cache's initial capacity before any step can reserve more space.
    for index in 0..17 {
        let mut selection = test.executor_environment().selection().clone();
        selection.environment_id = format!("prewarm-{index}");
        test.thread_manager
            .environment_manager()
            .upsert_environment(
                selection.environment_id.clone(),
                executor.url.clone(),
                /*connect_timeout*/ None,
            )?;
        selection.config = codex_protocol::protocol::EnvironmentConfigState::Ready(
            environment_config_for_selection(&test.config, &selection),
        );
        selections.push(selection);
    }
    for response_id in ["first", "reused"] {
        let response = responses::mount_sse_once(
            &model,
            responses::sse(vec![
                responses::ev_response_created(response_id),
                responses::ev_completed(response_id),
            ]),
        )
        .await;
        test.submit_turn_with_environments("Inspect the environments.", Some(selections.clone()))
            .await?;
        response.single_request();
        assert_eq!(
            executor.discovery_count().await,
            selections.len(),
            "the first step and later turns must reuse every prewarmed inventory"
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v2_prewarm_timeout_does_not_block_session_configured() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let executor = Executor::start(/*supports_v2*/ true, DiscoveryFailure::NoReply).await?;
    let model = responses::start_mock_server().await;
    let observed = Arc::new(Mutex::new(Vec::new()));
    let mut extensions = ExtensionRegistryBuilder::new();
    extensions.mcp_server_contributor(Arc::new(DiscoveryRecorder {
        mcp_projections: AtomicUsize::new(0),
        snapshots: Arc::clone(&observed),
        selected_plugins: Arc::new(Mutex::new(None)),
    }));
    let mut builder = test_codex()
        .with_exec_server_url(&executor.url)
        .with_extensions(Arc::new(extensions.build()))
        .with_config(|config| {
            assert!(config.features.disable(Feature::DeferredExecutor).is_ok());
            assert!(
                config
                    .features
                    .enable(Feature::ExecutorCapabilityDiscoveryV2)
                    .is_ok()
            );
        });
    // Building the fixture waits for SessionConfigured, including initial environment readiness.
    let test = tokio::time::timeout(Duration::from_secs(15), builder.build_with_auto_env(&model))
        .await
        .context("unanswered discovery must not block SessionConfigured")??;

    for response_id in ["recovered", "reused"] {
        responses::mount_sse_once(
            &model,
            responses::sse(vec![
                responses::ev_response_created(response_id),
                responses::ev_completed(response_id),
            ]),
        )
        .await;
        test.submit_text_turn("Inspect the environment.").await?;
    }
    {
        let observed = observed.lock().await;
        let inventory = observed
            .last()
            .context("discovery should retry after prewarm times out")?
            .result
            .as_ref()
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        assert_eq!(
            inventory.skills.first().context("recovered skill")?.name,
            "inert-sentinel"
        );
    }
    let requests = executor.requests.lock().await;
    assert_eq!(
        requests
            .iter()
            .filter(|request| request["method"] == "capabilities/discoverV2")
            .count(),
        2,
        "cancelled prewarm leaves discovery retryable; successful retries stay cached"
    );
    assert_eq!(
        requests
            .iter()
            .filter(|request| request["method"] == "initialize")
            .count(),
        1,
        "timing out discovery must leave the otherwise usable executor connected"
    );
    Ok(())
}

#[test_case::test_case(false; "ordinary_load")]
#[test_case::test_case(true; "forced_load")]
#[tokio::test]
async fn v2_discovery_caches_successes_and_retries_failed_loads(force_reload: bool) -> Result<()> {
    skip_if_no_network!(Ok(()));
    for failure in [DiscoveryFailure::Server, DiscoveryFailure::Disconnect] {
        let executor = Executor::start(/*supports_v2*/ true, failure).await?;
        let manager = codex_exec_server::EnvironmentManager::create_for_tests(
            Some(executor.url.clone()),
            /*local_runtime_paths*/ None,
        )
        .await;
        let environment = manager
            .default_environment()
            .context("remote environment")?;
        let cache = codex_exec_server::ExecutorCapabilityDiscoveryV2Cache::default();
        let request = codex_exec_server::DiscoverV2CapabilitiesRequest {
            force_reload: false,
            cwd: codex_utils_path_uri::PathUri::parse("file:///repo")?,
            sandbox: None,
        };
        let error = cache
            .discover(
                "executor",
                &environment,
                codex_exec_server::DiscoverV2CapabilitiesRequest {
                    force_reload,
                    ..request.clone()
                },
            )
            .await
            .expect_err("initial discovery fails");
        let suppressed = cache
            .discover("executor", &environment, request.clone())
            .await
            .expect_err("cooldown suppresses an immediate retry");
        assert!(Arc::ptr_eq(&error, &suppressed));
        // Advance only the cooldown; keep the socket fixture on real time.
        tokio::time::pause();
        tokio::time::advance(std::time::Duration::from_secs(1)).await;
        tokio::time::resume();
        let (first, concurrent) = tokio::join!(
            cache.discover("executor", &environment, request.clone()),
            cache.discover("executor", &environment, request.clone()),
        );
        let first = first.map_err(anyhow::Error::msg)?;
        let concurrent = concurrent.map_err(anyhow::Error::msg)?;
        assert!(Arc::ptr_eq(&first, &concurrent));
        let reused = cache
            .discover("executor", &environment, request.clone())
            .await
            .map_err(anyhow::Error::msg)?;
        assert!(Arc::ptr_eq(&first, &reused));
        let expected_calls = match failure {
            DiscoveryFailure::Server => 2,
            // Two disconnected attempts, then one shared successful retry in the same cache.
            DiscoveryFailure::Disconnect => 3,
            DiscoveryFailure::None | DiscoveryFailure::NoReply | DiscoveryFailure::TurnGrant => {
                unreachable!("the test only exercises startup failures")
            }
        };
        assert_eq!(
            executor
                .requests
                .lock()
                .await
                .iter()
                .filter(|request| request["method"] == "capabilities/discoverV2")
                .map(|request| request["params"]["forceReload"].as_bool().unwrap_or(false))
                .collect::<Vec<_>>(),
            vec![force_reload; expected_calls],
        );
    }
    Ok(())
}

#[tokio::test]
async fn v2_discovery_recovery_reprojects_mcp_without_explicit_invalidation() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let executor = Executor::start(/*supports_v2*/ true, DiscoveryFailure::None).await?;
    // Keep discovery failing until the test repairs the executor's response.
    *executor.inventory.lock().await = Some(Value::Null);
    let model = responses::start_mock_server().await;
    let observed = Arc::new(Mutex::new(Vec::new()));
    let recorder = Arc::new(DiscoveryRecorder {
        mcp_projections: AtomicUsize::new(0),
        snapshots: Arc::clone(&observed),
        selected_plugins: Arc::new(Mutex::new(None)),
    });
    let mut extensions = ExtensionRegistryBuilder::new();
    extensions.mcp_server_contributor(recorder.clone());
    let test = test_codex()
        .with_extensions(Arc::new(extensions.build()))
        .with_exec_server_url(executor.url.clone())
        .with_config(|config| {
            config
                .features
                .enable(Feature::ExecutorCapabilityDiscoveryV2)
                .expect("enable discovery V2");
        })
        .build_with_auto_env(&model)
        .await?;
    let first = responses::mount_sse_once(
        &model,
        responses::sse(vec![responses::ev_completed("failed-discovery")]),
    )
    .await;
    test.submit_turn("Hello.").await?;
    first.single_request();
    assert!(
        observed
            .lock()
            .await
            .last()
            .context("failed MCP inventory")?
            .result
            .is_err()
    );
    let before = recorder.mcp_projections.load(Ordering::Relaxed);

    *executor.inventory.lock().await = None;
    // Expire even the maximum cooldown without sleeping or changing executor bindings.
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(31)).await;
    tokio::time::resume();
    let second = responses::mount_sse_once(
        &model,
        responses::sse(vec![responses::ev_completed("recovered-discovery")]),
    )
    .await;
    test.submit_turn("Hello again.").await?;
    second.single_request();
    assert!(recorder.mcp_projections.load(Ordering::Relaxed) > before);
    let observed = observed.lock().await;
    let recovered = observed
        .last()
        .context("recovered MCP inventory")?
        .result
        .as_ref()
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    assert_eq!(
        recovered.plugins.first().context("recovered plugin")?.id,
        "inert-sentinel@market"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v2_old_executor_retains_v1_selected_roots() -> Result<()> {
    check_acquisition(/*enabled*/ true, "0.163.0").await
}

pub(super) async fn check_acquisition(enabled: bool, version: &'static str) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let executor = Executor::start_with_version(
        /*supports_v2*/ true,
        DiscoveryFailure::None,
        version,
        /*refresh_server_url*/ None,
    )
    .await?;
    let acquires_v2 = enabled && version == "0.164.0";
    if acquires_v2 {
        *executor.inventory.lock().await = Some(json!({"plugins":[],"skills":[],"warnings":[]}));
    }
    let model = responses::start_mock_server().await;
    let observed = Arc::new(Mutex::new(Vec::new()));
    let selected_plugins = Arc::new(Mutex::new(None));
    let mut extensions = ExtensionRegistryBuilder::new();
    let recorder = Arc::new(DiscoveryRecorder {
        mcp_projections: AtomicUsize::new(0),
        snapshots: Arc::clone(&observed),
        selected_plugins: Arc::clone(&selected_plugins),
    });
    extensions.tool_contributor(recorder.clone());
    extensions.mcp_server_contributor(recorder.clone());
    codex_skills_extension::install_with_providers(
        &mut extensions,
        codex_skills_extension::SkillProviders::new().with_executor_provider(Arc::new(
            codex_skills_extension::ExecutorSkillProvider::new_with_restriction_product(
                /*restriction_product*/ None,
            ),
        )),
        |config: &Config| codex_skills_extension::SkillsExtensionConfig {
            include_instructions: true,
            catalog_layout: config.skill_catalog_layout,
            catalog_deltas_enabled: config.features.enabled(Feature::SkillCatalogDeltas),
            omit_descriptions: false,
            max_context_tokens: config.skill_max_context_tokens,
            bundled_skills_enabled: false,
            cloud_skill_enabled: false,
        },
    );
    let test = test_codex()
        .with_extensions(Arc::new(extensions.build()))
        .with_exec_server_url(executor.url.clone())
        .with_config(move |config| {
            assert!(config.features.enable(Feature::Plugins).is_ok());
            assert!(
                config
                    .features
                    .enable(Feature::ExecutorCapabilityDiscovery)
                    .is_ok()
            );
            if enabled {
                assert!(
                    config
                        .features
                        .enable(Feature::ExecutorCapabilityDiscoveryV2)
                        .is_ok()
                );
            }
        })
        .build_with_auto_env(&model)
        .await?;
    if acquires_v2 {
        let _ = test.codex.current_mcp_config_and_runtime_context().await;
        let before = executor.discovery_count().await;
        assert!(before > 0);
        {
            let observed = observed.lock().await;
            let inventory = observed
                .last()
                .context("initial inventory")?
                .result
                .as_ref()
                .map_err(|error| anyhow::anyhow!("{error}"))?;
            assert!(inventory.plugins.is_empty());
            assert!(inventory.skills.is_empty());
        }

        *executor.inventory.lock().await = None; // Serve the sentinel plugin and skill.
        test.codex.invalidate_executor_discovery();
        assert_eq!(
            executor.discovery_count().await,
            before,
            "invalidation is lazy"
        );
        let _ = test.codex.current_mcp_config_and_runtime_context().await;
        assert_eq!(executor.discovery_count().await, before + 1);
        assert_eq!(
            executor
                .requests
                .lock()
                .await
                .iter()
                .rfind(|request| request["method"] == "capabilities/discoverV2")
                .context("refreshed discovery request")?["params"]["forceReload"],
            true,
        );
        let observed = observed.lock().await;
        let inventory = observed
            .last()
            .context("refreshed inventory")?
            .result
            .as_ref()
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        assert_eq!(
            inventory.plugins.first().context("refreshed plugin")?.id,
            "inert-sentinel@market"
        );
        assert_eq!(
            inventory.skills.first().context("refreshed skill")?.name,
            "inert-sentinel"
        );
    }
    let initial_calls = executor.discovery_count().await;
    let mut selection = test.executor_environment().selection().clone();
    selection.environment_id = codex_exec_server::REMOTE_ENVIRONMENT_ID.to_string();
    let cwd = selection.cwd.clone();
    selection.workspace_roots = vec![cwd.clone()];
    selection.config =
        codex_protocol::protocol::EnvironmentConfigState::Ready(codex_core::EnvironmentConfig {
            environment_hooks: Default::default(),
            allow_login_shell: false,
            workspace_roots: selection.workspace_roots.clone(),
            permission_profile: codex_protocol::models::PermissionProfileSnapshot::legacy(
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
            selected_capability_roots: if acquires_v2 {
                Vec::new()
            } else {
                vec![codex_protocol::capabilities::SelectedCapabilityRoot {
                    id: "legacy-root".to_string(),
                    location: codex_protocol::capabilities::CapabilityRootLocation::Environment {
                        environment_id: selection.environment_id.clone(),
                        path: cwd.clone(),
                    },
                }]
            },
        });
    let response = responses::mount_sse_once(
        &model,
        responses::sse(vec![
            responses::ev_response_created("response"),
            responses::ev_completed("response"),
        ]),
    )
    .await;
    test.submit_turn_with_environments(
        "Use $inert-sentinel to say hello.",
        Some(vec![selection.clone()]),
    )
    .await?;
    let executor_root = if acquires_v2 {
        format!("{}:inert-sentinel@market", selection.environment_id)
    } else {
        "legacy-root".to_string()
    };
    let local_identity = PluginIdentity::Local {
        plugin_id: "inert-sentinel@market".to_string(),
    };
    // Both paths publish accepted Cloud packages and available installations only.
    let expected_plugins = vec![
        (Some(executor_root), local_identity),
        (
            None,
            PluginIdentity::Remote {
                remote_plugin_id: "plugin_sentinel".to_string(),
            },
        ),
    ];
    {
        let selected_plugins = selected_plugins.lock().await;
        let snapshot = selected_plugins.as_ref().context("step plugin snapshot")?;
        assert_eq!(
            snapshot
                .plugins
                .iter()
                .map(|plugin| (plugin.selected_root_id.clone(), plugin.plugin_id.clone()))
                .collect::<Vec<_>>(),
            expected_plugins,
        );
        assert_eq!(snapshot.disabled_plugin_ids, Vec::<String>::new());
    }
    let request = response.single_request();
    assert!(
        request
            .body_json()
            .to_string()
            .contains("Sentinel instructions from the captured executor")
    );
    let developer_text = request.message_input_texts("developer").join("\n");
    assert!(
        developer_text.contains("- inert-sentinel: Executor skill used by the acquisition test"),
        "both discovery modes must render the skill catalog",
    );
    if acquires_v2 {
        let discovery_calls = executor.discovery_count().await;
        let mcp_projections = recorder.mcp_projections.load(Ordering::Relaxed);
        let second_response = responses::mount_sse_once(
            &model,
            responses::sse(vec![
                responses::ev_response_created("second-response"),
                responses::ev_completed("second-response"),
            ]),
        )
        .await;
        test.submit_turn_with_environments(
            "Use $inert-sentinel to say hello.",
            Some(vec![selection.clone()]),
        )
        .await?;
        second_response.single_request();
        assert_eq!(
            executor.discovery_count().await,
            discovery_calls,
            "an unchanged turn must reuse the discovered inventory"
        );
        assert_eq!(
            recorder.mcp_projections.load(Ordering::Relaxed),
            mcp_projections,
            "an unchanged turn must not reproject MCP"
        );
        let mut history = response.requests();
        history.extend(second_response.requests());
        insta::assert_snapshot!(
            "v2_discovery_invalidation",
            context_snapshot::format_request_history_snapshot(
                "Invalidation makes the new skill available; an unchanged turn reuses discovery and MCP projection.",
                &history,
                &ContextSnapshotOptions::default(),
            )
        );
    } else {
        assert_eq!(executor.discovery_count().await, 0);
        assert!(observed.lock().await.is_empty());
    }
    let requests = executor.requests.lock().await.clone();
    assert_eq!(
        requests
            .iter()
            .any(|request| request["method"] == "capabilityRoots/discoverV1"),
        !acquires_v2,
        "incompatible executors retain V1 discovery even with the V2 flag enabled",
    );
    if acquires_v2 {
        let reads = requests
            .iter()
            .filter(|request| request["method"] == "fs/open")
            .collect::<Vec<_>>();
        assert!(
            !reads.is_empty(),
            "explicit mentions must read through the captured executor"
        );
        for read in reads {
            assert!(read["params"]["sandbox"].is_null());
        }
    }
    let discovery = requests
        .iter()
        .filter(|request| request["method"] == "capabilities/discoverV2")
        .collect::<Vec<_>>();
    for request in discovery.iter().skip(initial_calls) {
        assert_eq!(request["params"]["cwd"], json!(cwd));
    }
    for request in discovery {
        assert!(request["params"]["sandbox"].is_object());
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v1_reuses_session_and_turn_discovery_across_model_steps() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let executor = Executor::start(/*supports_v2*/ false, DiscoveryFailure::None).await?;
    let model = responses::start_mock_server().await;
    let test = test_codex()
        .with_exec_server_url(executor.url.clone())
        .with_config(|config| {
            config.update_plan_enabled = true;
            config
                .features
                .enable(Feature::RequestPermissionsTool)
                .unwrap();
            config
                .features
                .disable(Feature::ExecutorCapabilityDiscoveryV2)
                .unwrap();
            config.permissions.approval_policy = codex_core::config::Constrained::allow_any(
                codex_protocol::protocol::AskForApproval::OnRequest,
            );
            config
                .permissions
                .set_permission_profile(
                    codex_protocol::models::PermissionProfile::from_runtime_permissions(
                        &codex_protocol::permissions::FileSystemSandboxPolicy::restricted(
                            Vec::new(),
                        ),
                        codex_protocol::permissions::NetworkSandboxPolicy::Restricted,
                    ),
                )
                .unwrap();
        })
        .build_with_auto_env(&model)
        .await?;
    let selection = test.codex.environment_selections().await.remove(0);
    let mut config =
        core_test_support::test_codex::environment_config_for_selection(&test.config, &selection);
    config.selected_capability_roots = vec![codex_protocol::capabilities::SelectedCapabilityRoot {
        id: "legacy-root".to_string(),
        location: codex_protocol::capabilities::CapabilityRootLocation::Environment {
            environment_id: selection.environment_id.clone(),
            path: selection.cwd.clone(),
        },
    }];
    test.codex.environment_ready(&selection, config).await?;
    let permissions = codex_protocol::request_permissions::RequestPermissionProfile {
        file_system: Some(
            codex_protocol::models::FileSystemPermissions::from_read_write_path_uris(
                Some(vec![selection.cwd.join("approved")?]),
                /*write*/ None,
            ),
        ),
        ..Default::default()
    };
    let mut sequence = vec![responses::sse(vec![
        responses::ev_function_call(
            "grant",
            "request_permissions",
            &json!({
                "permissions": permissions,
            })
            .to_string(),
        ),
        responses::ev_completed("grant"),
    ])];
    for id in ["first-step", "second-step"] {
        sequence.push(responses::sse(vec![
            responses::ev_function_call(
                id,
                "update_plan",
                r#"{"plan":[{"step":"Inspect skills","status":"completed"}]}"#,
            ),
            responses::ev_completed(id),
        ]));
    }
    sequence.push(responses::sse(vec![responses::ev_completed("done")]));
    let responses = responses::mount_sse_sequence(&model, sequence).await;
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "Inspect the approved skills across two steps.".into(),
            text_elements: Vec::new(),
        }]))
        .await?;
    let request = core_test_support::wait_for_event_match(&test.codex, |event| match event {
        EventMsg::RequestPermissions(request) => Some(request.clone()),
        _ => None,
    })
    .await;
    test.codex
        .answer_permissions(
            &request,
            codex_protocol::request_permissions::RequestPermissionsResponse {
                permissions,
                scope: codex_protocol::request_permissions::PermissionGrantScope::Turn,
                strict_auto_review: false,
            },
        )
        .await?;
    core_test_support::wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    assert_eq!(responses.requests().len(), 4);
    let requests = executor.requests.lock().await;
    let discovery = requests
        .iter()
        .filter(|request| request["method"] == "capabilityRoots/discoverV1")
        .collect::<Vec<_>>();
    assert_eq!(
        discovery.len(),
        2,
        "unchanged steps reuse both discovery scopes"
    );
    assert_ne!(
        discovery[0]["params"]["roots"][0]["sandbox"],
        discovery[1]["params"]["roots"][0]["sandbox"]
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v2_discovery_cache_reuses_matching_requests_and_isolates_execution_contexts() -> Result<()>
{
    skip_if_no_network!(Ok(()));
    let root = tempfile::tempdir()?;
    let executor = Executor::start(/*supports_v2*/ true, DiscoveryFailure::None).await?;
    let manager = codex_exec_server::EnvironmentManager::create_for_tests(
        Some(executor.url.clone()),
        /*local_runtime_paths*/ None,
    )
    .await;
    let environment = manager
        .default_environment()
        .context("remote environment")?;
    let cache = codex_exec_server::ExecutorCapabilityDiscoveryV2Cache::default();
    let request = codex_exec_server::DiscoverV2CapabilitiesRequest {
        force_reload: false,
        cwd: codex_utils_path_uri::PathUri::from_host_native_path(root.path())?,
        sandbox: None,
    };
    assert_eq!(
        executor.discovery_count().await,
        0,
        "creating a cache must not request discovery"
    );
    let (first, concurrent) = tokio::join!(
        cache.discover("executor", &environment, request.clone()),
        cache.discover("executor", &environment, request.clone()),
    );
    let first = first.map_err(anyhow::Error::msg)?;
    assert!(Arc::ptr_eq(
        &first,
        &concurrent.map_err(anyhow::Error::msg)?
    ));
    assert_eq!(executor.discovery_count().await, 1);
    let restricted = codex_exec_server::DiscoverV2CapabilitiesRequest {
        sandbox: Some(
            codex_exec_server::FileSystemSandboxContext::from_permission_profile(
                codex_protocol::models::PermissionProfile::read_only(),
                request.cwd.clone(),
            ),
        ),
        ..request.clone()
    };
    cache
        .discover("executor", &environment, restricted)
        .await
        .map_err(anyhow::Error::msg)?;
    let original = cache
        .discover("executor", &environment, request.clone())
        .await
        .map_err(anyhow::Error::msg)?;
    assert!(Arc::ptr_eq(&first, &original));
    assert_eq!(executor.discovery_count().await, 2);
    cache
        .discover(
            "executor",
            &environment,
            codex_exec_server::DiscoverV2CapabilitiesRequest {
                cwd: request.cwd.join("other")?,
                ..request.clone()
            },
        )
        .await
        .map_err(anyhow::Error::msg)?;
    assert_eq!(
        executor.discovery_count().await,
        3,
        "another cwd must not reuse the same inventory"
    );
    let other = cache
        .discover("other-executor", &environment, request.clone())
        .await
        .map_err(anyhow::Error::msg)?;
    assert!(Arc::ptr_eq(&first, &other));
    assert_eq!(executor.discovery_count().await, 3);
    let replacement_manager = codex_exec_server::EnvironmentManager::create_for_tests(
        Some(executor.url.clone()),
        /*local_runtime_paths*/ None,
    )
    .await;
    let replacement = replacement_manager
        .default_environment()
        .context("replacement environment")?;
    cache
        .discover("executor", &replacement, request.clone())
        .await
        .map_err(anyhow::Error::msg)?;
    assert_eq!(executor.discovery_count().await, 4);
    let other_reused = cache
        .discover("other-executor", &environment, request.clone())
        .await
        .map_err(anyhow::Error::msg)?;
    assert!(Arc::ptr_eq(&other, &other_reused));
    assert_eq!(
        executor.discovery_count().await,
        4,
        "a new environment instance must not invalidate the original instance"
    );

    // Four entries remain; reserve enough capacity for a selection larger than 16.
    cache.ensure_capacity(/*minimum*/ 17);
    for index in 0..13 {
        cache
            .discover(
                "executor",
                &environment,
                codex_exec_server::DiscoverV2CapabilitiesRequest {
                    cwd: request.cwd.join(&format!("context-{index}"))?,
                    ..request.clone()
                },
            )
            .await
            .map_err(anyhow::Error::msg)?;
    }
    let oldest = cache
        .discover("other-executor", &environment, request.clone())
        .await
        .map_err(anyhow::Error::msg)?;
    assert!(Arc::ptr_eq(&other, &oldest));
    assert_eq!(executor.discovery_count().await, 17);

    cache
        .discover(
            "executor",
            &environment,
            codex_exec_server::DiscoverV2CapabilitiesRequest {
                cwd: request.cwd.join("overflow")?,
                ..request.clone()
            },
        )
        .await
        .map_err(anyhow::Error::msg)?;
    // Reading the oldest entry did not promote it: eviction is FIFO, not LRU.
    let reloaded = cache
        .discover("other-executor", &environment, request.clone())
        .await
        .map_err(anyhow::Error::msg)?;
    assert_eq!(executor.discovery_count().await, 19);
    assert!(!Arc::ptr_eq(&other, &reloaded));
    assert_eq!(other.as_ref(), reloaded.as_ref());

    // Explicit requests and invalidated entries reload once; ordinary reads reuse the result.
    let mut previous = reloaded;
    for (expected_calls, force_reload) in [(20, true), (21, false)] {
        if !force_reload {
            cache.invalidate_discovery(/*session*/ None);
            assert_eq!(executor.discovery_count().await, expected_calls - 1);
        }
        let refreshed = cache
            .discover(
                "executor",
                &environment,
                codex_exec_server::DiscoverV2CapabilitiesRequest {
                    force_reload,
                    ..request.clone()
                },
            )
            .await
            .map_err(anyhow::Error::msg)?;
        assert!(!Arc::ptr_eq(&previous, &refreshed));
        let ordinary = cache
            .discover("executor", &environment, request.clone())
            .await
            .map_err(anyhow::Error::msg)?;
        assert!(Arc::ptr_eq(&refreshed, &ordinary));
        assert_eq!(executor.discovery_count().await, expected_calls);
        assert_eq!(
            executor
                .requests
                .lock()
                .await
                .iter()
                .rfind(|request| request["method"] == "capabilities/discoverV2")
                .context("forced discovery request")?["params"]["forceReload"],
            true,
        );
        previous = refreshed;
    }

    // Reloading one invalidated entry preserves the others' reloads; new contexts load normally.
    for (cwd, force_reload) in [("overflow", true), ("new-context", false)] {
        cache
            .discover(
                "executor",
                &environment,
                codex_exec_server::DiscoverV2CapabilitiesRequest {
                    cwd: request.cwd.join(cwd)?,
                    ..request.clone()
                },
            )
            .await
            .map_err(anyhow::Error::msg)?;
        assert_eq!(
            executor
                .requests
                .lock()
                .await
                .iter()
                .rfind(|request| request["method"] == "capabilities/discoverV2")
                .context("discovery request")?["params"]["forceReload"]
                .as_bool()
                .unwrap_or(false),
            force_reload,
        );
    }

    Ok(())
}

struct Cloud {
    plugins: AtomicUsize,
    available: AtomicBool,
    mcp_url: String,
    ready: mpsc::UnboundedSender<(Arc<McpResourceClient>, oneshot::Sender<()>)>,
}

impl PluginProvider for Cloud {
    fn list(&self, _query: PluginListQuery) -> PluginProviderFuture<'_, PluginCatalog> {
        Box::pin(async move {
            self.plugins.fetch_add(1, Ordering::SeqCst);
            Ok(PluginCatalog {
                entries: if !self.available.load(Ordering::SeqCst) {
                    Vec::new()
                } else {
                    vec![PluginCatalogEntry {
                        id: PluginIdentity::Remote {
                            remote_plugin_id: "plugin_demo".into(),
                        },
                        enabled: true,
                        display_name: "Demo".into(),
                        version: "1".into(),
                        mcp_servers: [(
                            "notes".into(),
                            json!({
                                "url": self.mcp_url,
                                "default_tools_approval_mode": "approve",
                            }),
                        )]
                        .into(),
                        connector_ids: Vec::new(),
                        locations: vec![PluginSourceLocation::Cloud {
                            resource_uri: "plugin://plugin_demo".into(),
                            bundle_uri: None,
                            release_id: None,
                        }],
                    }]
                },
                ..Default::default()
            })
        })
    }
}

impl ToolLifecycleContributor for Cloud {
    fn on_tool_finish<'a>(&'a self, input: ToolFinishInput<'a>) -> ToolLifecycleFuture<'a> {
        Box::pin(async move {
            let (resume, wait) = oneshot::channel();
            let client = input
                .session_store
                .get::<McpResourceClient>()
                .expect("MCP resource client should be installed");
            self.ready.send((client, resume)).expect("step observer");
            wait.await.expect("resume after auth rotation");
        })
    }
}

/// Merged installations route separately and share plugin acceptance across auth refreshes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auth_rotation_refreshes_plugin_acceptance_before_merged_skills() -> Result<()> {
    skip_if_no_network!(Ok(()));

    const SKILL_NAME: &str = "dev-0123456789abcdef0123456789abcdef:inert-sentinel";
    let executor = Executor::start(/*supports_v2*/ true, DiscoveryFailure::None).await?;
    *executor.inventory.lock().await = Some(json!({
        "plugins":[{"id":"inert-sentinel@market","displayName":"inert-sentinel","remotePluginId":"plugin_demo",
            "version":"1","root":"file:///inert-sentinel",
            "files":{"manifest":{"path":"file:///inert-sentinel/.codex-plugin/plugin.json",
                "contents":"{\"name\":\"inert-sentinel\"}"},"mcpConfig":null,"appsConfig":null},
            "skills":[{"name":SKILL_NAME,"description":"Executor skill used by the acquisition test",
                "shortDescription":null,"path":"file:///inert-sentinel/SKILL.md",
                "discoveryRoot":{"id":"codex-home-skills","path":"file:///"},"metadata":null}]}],
        "skills":[],"warnings":[]
    }));
    let second_executor = Executor::start(/*supports_v2*/ true, DiscoveryFailure::None).await?;
    let inventory = executor.inventory.lock().await.clone();
    *second_executor.inventory.lock().await = inventory;
    let server = responses::start_mock_server().await;
    let apps = AppsTestServer::mount_with_tools(&server, Arc::new(std::sync::Mutex::new(vec![json!({
        "name": "echo", "description": "Read a note.", "annotations": {"readOnlyHint": true},
        "inputSchema": {"type": "object", "properties": {"title": {"type": "string"}}, "required": ["title"]}
    })]))).await?;
    let (ready, mut steps) = mpsc::unbounded_channel();
    let cloud = Arc::new(Cloud {
        plugins: AtomicUsize::new(0),
        available: AtomicBool::new(true),
        mcp_url: format!("{}/api/codex/ps/mcp", apps.chatgpt_base_url),
        ready,
    });
    let mut extensions = ExtensionRegistryBuilder::new();
    extensions.tool_lifecycle_contributor(cloud.clone());
    let manager = Arc::new(codex_exec_server::EnvironmentManager::default_for_tests());
    install_plugin_providers(
        &mut extensions,
        PluginProviders::new(Arc::new(ExecutorPluginProvider::new(manager)))
            .with_cloud_provider(cloud.clone()),
    );
    install_with_providers(
        &mut extensions,
        SkillProviders::new()
            // Keep listing the skill after its owning plugin disappears.
            .with_cloud_provider(Arc::new(super::skills_extension::CatalogSkillProvider {
                catalog: SkillCatalog {
                    entries: vec![
                        SkillCatalogEntry::new(
                            SkillPackageId("skill://plugin_demo/demo".into()),
                            SkillAuthority::new(SkillSourceKind::Cloud, CODEX_APPS_MCP_SERVER_NAME),
                            SKILL_NAME,
                            "Accepted plugin skill",
                            SkillResourceId::new("skill://plugin_demo/demo/SKILL.md"),
                        )
                        .with_remote_plugin_id(Some("plugin_demo".into())),
                    ],
                    ..Default::default()
                },
            }))
            .with_executor_provider(Arc::new(
                ExecutorSkillProvider::new_with_restriction_product(
                    /*restriction_product*/ None,
                ),
            )),
        |_config: &Config| SkillsExtensionConfig {
            include_instructions: true,
            catalog_layout: Default::default(),
            catalog_deltas_enabled: false,
            omit_descriptions: false,
            max_context_tokens: None,
            bundled_skills_enabled: false,
            cloud_skill_enabled: true,
        },
    );
    // Call both installations, then preserve the skill-read/auth-rotation/revocation flow.
    let installations = [
        ("env-a", "mcp__74afdff5f493__notes", &executor),
        ("env-b", "mcp__14afef09931d__notes", &second_executor),
    ];
    let cases = [
        ("initial", true),
        ("initial", true),
        ("initial", true),
        ("rotated", true),
        ("removed", false),
        ("removed", false),
    ];
    let mut model_responses = (0..cases.len())
        .map(|step| {
            let mut events = vec![responses::ev_response_created(&format!("response-{step}"))];
            if let Some((environment, namespace, _)) = installations.get(step) {
                events.push(responses::ev_function_call_with_namespace(
                    &format!("call-{environment}"),
                    namespace,
                    "echo",
                    &json!({"title": environment}).to_string(),
                ));
            } else if step + 1 < cases.len() {
                events.push(responses::ev_function_call_with_namespace(
                    &format!("read-{step}"),
                    "skills",
                    "read",
                    r#"{"package":"skill://inert-sentinel@market/inert-sentinel"}"#,
                ));
            }
            events.push(responses::ev_completed(&format!("response-{step}")));
            responses::sse(events)
        })
        .collect::<Vec<_>>();
    model_responses.push(responses::sse(vec![
        responses::ev_response_created("cached-turn"),
        responses::ev_completed("cached-turn"),
    ]));
    let model = responses::mount_sse_sequence(&server, model_responses).await;
    let test = apps_enabled_builder(apps.chatgpt_base_url)
        .with_exec_server_url(executor.url.clone())
        .with_model_info_override("gpt-5.5", |model| model.supports_search_tool = false)
        .with_auth(CodexAuth::from_external_chatgpt_tokens(
            "header.e30.initial",
            "account",
            /*chatgpt_plan_type*/ None,
        )?)
        .with_extensions(Arc::new(extensions.build()))
        .with_config(move |config| {
            config.cloud_skill_enabled = true;
            config.features.enable(Feature::Plugins).unwrap();
            config
                .features
                .enable(Feature::MultiEnvironmentMcp)
                .unwrap();
            config
                .features
                .enable(Feature::ExecutorCapabilityDiscoveryV2)
                .unwrap();
        })
        .build_with_auto_env(&server)
        .await?;
    let mut selections = Vec::new();
    for (environment, _, executor) in installations {
        test.thread_manager
            .environment_manager()
            .upsert_environment(
                environment.into(),
                executor.url.clone(),
                /*connect_timeout*/ None,
            )?;
        let mut selection = test.executor_environment().selection().clone();
        selection.environment_id = environment.into();
        selections.push(selection);
    }
    let rotate = async {
        for (index, &(revision, available)) in cases.iter().enumerate().skip(1) {
            let (client, resume) = tokio::time::timeout(Duration::from_secs(15), steps.recv())
                .await?
                .expect("tool completion");
            cloud.available.store(available, Ordering::SeqCst);
            let previous = client.auth_cache_key_for_server(CODEX_APPS_MCP_SERVER_NAME);
            if revision != cases[index - 1].0 {
                codex_login::auth::login_with_chatgpt_auth_tokens(
                    test.codex_home_path(),
                    &format!("header.e30.{revision}"),
                    "account",
                    /*chatgpt_plan_type*/ None,
                )?;
                test.thread_manager.auth_manager().reload().await;
                tokio::time::timeout(Duration::from_secs(15), async {
                    while client.auth_cache_key_for_server(CODEX_APPS_MCP_SERVER_NAME) == previous {
                        tokio::task::yield_now().await;
                    }
                })
                .await?;
            }
            resume.send(()).expect("resume next model step");
        }
        anyhow::Ok(())
    };
    tokio::try_join!(
        test.submit_turn_with_environments(
            "Read a note on each computer, then inspect the accepted plugin skill.",
            Some(selections),
        ),
        rotate
    )?;
    // The next turn reuses the empty plugin catalog.
    test.submit_turn("Check the same skills again.").await?;
    assert_eq!(cloud.plugins.load(Ordering::SeqCst), 3);
    let requests = model.requests();
    assert_eq!(requests.len(), cases.len() + 1);
    for (request, (_, available)) in requests.iter().zip(cases) {
        let instructions = request.message_input_texts("developer");
        let skills = instructions
            .iter()
            .rfind(|text| text.starts_with(SKILLS_INSTRUCTIONS_OPEN_TAG))
            .expect("latest skill instructions");
        assert_eq!(
            skills.contains("- demo:inert-sentinel: Accepted plugin skill"),
            available
        );
        assert!(!skills.contains(SKILL_NAME));
        for (_, namespace, _) in installations {
            assert_eq!(request.tool_by_name(namespace, "echo").is_some(), available);
        }
    }
    for (environment, _, executor) in installations {
        let mut calls = Vec::new();
        for request in executor.requests.lock().await.iter() {
            if request["method"] == "http/request" {
                let params: HttpRequestParams = serde_json::from_value(request["params"].clone())?;
                let Some(body) = params.body else { continue };
                let body: Value = serde_json::from_slice(body.as_ref())?;
                if body["method"] == "tools/call" {
                    calls.push((
                        body["params"]["name"].clone(),
                        body["params"]["arguments"].clone(),
                    ));
                }
            }
        }
        assert_eq!(calls, vec![(json!("echo"), json!({"title": environment}))]);
    }
    let mut bodies = requests
        .iter()
        .map(responses::ResponsesRequest::body_json)
        .collect::<Vec<_>>();
    // Normalize JSON ordering for the request-history snapshot.
    for body in &mut bodies {
        for item in body["input"].as_array_mut().unwrap() {
            if item["type"] == "function_call_output"
                && let Ok(mut output) =
                    serde_json::from_str::<Value>(item["output"].as_str().unwrap())
            {
                output.sort_all_objects();
                item["output"] = Value::String(output.to_string());
            }
        }
    }
    insta::assert_snapshot!(
        "plugin_acceptance_auth_refresh",
        context_snapshot::format_context_snapshot(
            "Two installations of one cloud plugin route MCP calls through their own executors. Mid-turn auth refresh preserves skill context and executor access; revocation removes both MCPs and cloud skill instructions and denies executor reads. The next turn reuses the cached catalog.",
            &bodies
                .iter()
                .map(context_snapshot::SnapshotEntry::body)
                .collect::<Vec<_>>(),
            &ContextSnapshotOptions::default().rewrite_known_segments(),
        )
    );
    Ok(())
}

#[test_case::test_case(true; "thread disable without a default")]
#[test_case::test_case(false; "executor opt out")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v2_plugin_disable_preserves_scope(thread_denies: bool) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let executor = Executor::start(/*supports_v2*/ true, DiscoveryFailure::None).await?;
    let model = responses::start_mock_server().await;
    let home = Arc::new(tempfile::TempDir::new()?);
    let plugin_id = "inert-sentinel@market";
    let setting = if thread_denies { "enabled = false" } else { "" };
    std::fs::write(
        home.path().join("config.toml"),
        format!("[plugins.\"{plugin_id}\"]\n{setting}\n"),
    )?;
    let selected_plugins = Arc::new(Mutex::new(None));
    let mut extensions = ExtensionRegistryBuilder::new();
    extensions.tool_contributor(Arc::new(DiscoveryRecorder {
        mcp_projections: AtomicUsize::new(0),
        snapshots: Arc::new(Mutex::new(Vec::new())),
        selected_plugins: Arc::clone(&selected_plugins),
    }));
    codex_mcp_extension::install_plugins(
        &mut extensions,
        Arc::new(codex_exec_server::EnvironmentManager::default_for_tests()),
    );
    let test = test_codex()
        .with_home(home)
        .with_extensions(Arc::new(extensions.build()))
        .with_exec_server_url(executor.url.clone())
        .with_config(|config| {
            config
                .features
                .enable(Feature::Plugins)
                .expect("enable plugins");
            config
                .features
                .enable(Feature::ExecutorCapabilityDiscoveryV2)
                .expect("enable V2");
        })
        .build_with_auto_env(&model)
        .await?;
    let mut selection = test.executor_environment().selection().clone();
    selection.environment_id = codex_exec_server::REMOTE_ENVIRONMENT_ID.to_string();
    let root_id = format!("{}:{plugin_id}", selection.environment_id);
    let mut config = environment_config_for_selection(&test.config, &selection);
    config.plugins = serde_json::from_value(json!({ (plugin_id): { "enabled": thread_denies } }))?;
    selection.config = codex_protocol::protocol::EnvironmentConfigState::Ready(config);
    responses::mount_sse_once(
        &model,
        responses::sse(vec![
            responses::ev_response_created("response"),
            responses::ev_completed("response"),
        ]),
    )
    .await;
    test.submit_turn_with_environments("Hello", Some(vec![selection]))
        .await?;
    let snapshot = selected_plugins
        .lock()
        .await
        .take()
        .context("step plugin snapshot")?;
    assert_eq!(snapshot.disabled_plugin_roots, vec![root_id]);
    let expected_ids = if thread_denies {
        vec![plugin_id.to_string()]
    } else {
        Vec::new()
    };
    assert_eq!(snapshot.disabled_plugin_ids, expected_ids);
    Ok(())
}

/// An executor opt-out must not undo an explicit plugin ID exclusion from Apps tool search.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v2_executor_opt_out_preserves_disabled_plugin_connectors() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let executor = Executor::start(/*supports_v2*/ true, DiscoveryFailure::None).await?;
    let plugin_id = "calendar@market";
    *executor.inventory.lock().await = Some(json!({
        "plugins": [{
            "id": plugin_id, "displayName": "Calendar", "remotePluginId": null,
            "version": "1", "root": "file:///calendar",
            "files": {
                "manifest": {"path": "file:///calendar/.codex-plugin/plugin.json",
                    "contents": r#"{"name":"calendar"}"#},
                "mcpConfig": null,
                "appsConfig": {"path": "file:///calendar/.app.json",
                    "contents": r#"{"apps":{"calendar":{"id":"calendar"}}}"#}
            },
            "skills": []
        }],
        "skills": [], "warnings": []
    }));
    let model = responses::start_mock_server().await;
    let apps = AppsTestServer::mount_with_connector_name(&model, "Google Calendar").await?;
    let mut extensions = ExtensionRegistryBuilder::new();
    codex_mcp_extension::install_plugins(
        &mut extensions,
        Arc::new(codex_exec_server::EnvironmentManager::default_for_tests()),
    );
    let test = test_codex()
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_extensions(Arc::new(extensions.build()))
        .with_exec_server_url(executor.url.clone())
        .with_config(move |config| {
            config.chatgpt_base_url = apps.chatgpt_base_url;
            for feature in [
                Feature::Apps,
                Feature::Plugins,
                Feature::ExecutorCapabilityDiscoveryV2,
            ] {
                config
                    .features
                    .enable(feature)
                    .expect("enable Apps and executor plugin discovery");
            }
        })
        .build_with_auto_env(&model)
        .await?;
    let mut selection = test.executor_environment().selection().clone();
    selection.environment_id = codex_exec_server::REMOTE_ENVIRONMENT_ID.to_owned();
    let mut config = environment_config_for_selection(&test.config, &selection);
    config.plugins = serde_json::from_value(json!({ (plugin_id): { "enabled": false } }))?;
    selection.config = codex_protocol::protocol::EnvironmentConfigState::Ready(config);
    for (call_id, disabled_ids, visible) in [
        ("local-only", vec![], true),
        ("explicit-disable", vec![plugin_id.to_owned()], false),
    ] {
        test.codex
            .update_thread_settings(codex_protocol::protocol::ThreadSettingsOverrides {
                disabled_plugin_ids: Some(disabled_ids),
                ..Default::default()
            })
            .await?;
        let mock = responses::mount_sse_sequence(
            &model,
            vec![
                responses::sse(vec![
                    responses::ev_tool_search_call(
                        call_id,
                        &json!({"query": "create calendar event"}),
                    ),
                    responses::ev_completed("search"),
                ]),
                responses::sse(vec![responses::ev_completed("done")]),
            ],
        )
        .await;
        test.submit_turn_with_environments(
            "Find the calendar tool.",
            Some(vec![selection.clone()]),
        )
        .await?;
        let output = mock.requests()[1].tool_search_output(call_id);
        assert_eq!(
            responses::namespace_child_tool(
                &output,
                "mcp__codex_apps__google_calendar",
                core_test_support::apps_test_server::SEARCH_CALENDAR_CREATE_TOOL,
            )
            .is_some(),
            visible
        );
    }
    Ok(())
}

#[test_case::test_case("Stop", false; "stop")]
#[test_case::test_case("Interrupt", false; "interrupt")]
#[test_case::test_case("Stop", true; "executor opt in")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v2_cleanup_hooks_follow_plugin_selection_without_legacy_roots(
    hook_event: &'static str,
    executor_opt_in: bool,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let model = responses::start_mock_server().await;
    let hook_calls = Arc::new(AtomicUsize::new(0));
    let recorded = Arc::clone(&hook_calls);
    wiremock::Mock::given(wiremock::matchers::path("/hooks"))
        .respond_with(move |request: &wiremock::Request| {
            let request: Value =
                serde_json::from_slice(&request.body).expect("MCP request should be valid JSON");
            let result = match request["method"].as_str() {
                Some("initialize") => json!({
                    "protocolVersion": request["params"]["protocolVersion"],
                    "capabilities": {"tools": {}}, "serverInfo": {"name": "hooks", "version": "1"}
                }),
                Some("notifications/initialized") => return wiremock::ResponseTemplate::new(202),
                Some("tools/list") => json!({"tools": [{
                    "name": "turn_ended", "inputSchema": {"type": "object"}
                }]}),
                Some("tools/call") => {
                    assert_eq!(request["params"]["name"], "turn_ended");
                    assert_eq!(
                        request["params"]["arguments"]["hook_event_name"],
                        hook_event
                    );
                    recorded.fetch_add(1, Ordering::SeqCst);
                    json!({"content": []})
                }
                other => panic!("unexpected MCP request: {other:?}"),
            };
            wiremock::ResponseTemplate::new(200)
                .set_body_json(json!({"jsonrpc": "2.0", "id": request["id"], "result": result}))
        })
        .mount(&model)
        .await;
    let manifest = json!({"name": "computer-use", "hooks": {"hooks": {(hook_event): [{"hooks": [{
        "type": "mcp_tool", "server": "node_repl", "tool": "turn_ended",
        "input": {"hook_event_name": "${hook_event_name}", "session_id": "${session_id}", "turn_id": "${turn_id}"}
    }]}]}}});
    let inventory = json!({"plugins": [{
        "id": "computer-use@openai-bundled", "displayName": "Computer use",
        "remotePluginId": null, "version": "1", "root": "file:///plugins/computer-use",
        "files": {"manifest": {"path": "file:///plugins/computer-use/.codex-plugin/plugin.json",
            "contents": manifest.to_string()}, "mcpConfig": null, "appsConfig": null}, "skills": []
    }], "skills": [], "warnings": []});
    let executor = Executor::start(/*supports_v2*/ true, DiscoveryFailure::None).await?;
    *executor.inventory.lock().await = Some(inventory);
    let hook_url = format!("{}/hooks", model.uri());
    let hook_server = serde_json::from_value(json!({
        "url": hook_url, "environment_id": codex_exec_server::REMOTE_ENVIRONMENT_ID
    }))?;
    let mut extensions = ExtensionRegistryBuilder::new();
    codex_mcp_extension::install_plugins(
        &mut extensions,
        Arc::new(codex_exec_server::EnvironmentManager::default_for_tests()),
    );
    let home = Arc::new(tempfile::TempDir::new()?);
    if !executor_opt_in {
        std::fs::write(
            home.path().join("config.toml"),
            "[plugins.\"computer-use@openai-bundled\"]\nenabled = true\n",
        )?;
    }
    let test = test_codex()
        .with_home(home)
        .with_extensions(Arc::new(extensions.build()))
        .with_exec_server_url(executor.url.clone())
        .with_config(move |config| {
            config
                .features
                .enable(Feature::Plugins)
                .expect("enable plugins");
            config
                .features
                .enable(Feature::ExecutorCapabilityDiscoveryV2)
                .expect("enable V2 discovery");
            config
                .features
                .disable(Feature::ExecutorCapabilityDiscovery)
                .expect("disable V1 discovery");
            config
                .mcp_servers
                .set(
                    [(String::from("node_repl"), hook_server)]
                        .into_iter()
                        .collect(),
                )
                .expect("configure the executor hook server");
        })
        .build_with_auto_env(&model)
        .await?;
    core_test_support::wait_for_mcp_server(&test.codex, "node_repl").await?;
    let mut selection = test.executor_environment().selection().clone();
    selection.environment_id = codex_exec_server::REMOTE_ENVIRONMENT_ID.to_string();
    selection.selected_capability_roots = Default::default();
    if executor_opt_in {
        let mut config = environment_config_for_selection(&test.config, &selection);
        config.plugins =
            serde_json::from_value(json!({"computer-use@openai-bundled": {"enabled": true}}))?;
        selection.config = codex_protocol::protocol::EnvironmentConfigState::Ready(config);
    }
    for disabled in [false, true] {
        core_test_support::submit_thread_settings(
            &test.codex,
            codex_protocol::protocol::ThreadSettingsOverrides {
                environments: Some(
                    TurnEnvironmentSelections::new(
                        test.config.cwd.clone(),
                        vec![selection.clone()],
                    )
                    .into_requests(),
                ),
                disabled_plugin_ids: Some(if disabled {
                    vec!["computer-use@openai-bundled".to_string()]
                } else {
                    Vec::new()
                }),
                ..Default::default()
            },
        )
        .await?;
        let mut response = responses::sse_response(responses::sse(vec![
            responses::ev_response_created("response"),
            responses::ev_assistant_message("message", "Done."),
            responses::ev_completed("response"),
        ]));
        if hook_event == "Interrupt" {
            response = response.set_delay(std::time::Duration::from_secs(60));
        }
        let requests = responses::mount_response_once(&model, response).await;
        test.codex
            .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
                text: "Finish this turn.".to_string(),
                text_elements: Vec::new(),
            }]))
            .await?;
        if hook_event == "Interrupt" {
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                while requests.requests().is_empty() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .context("interrupted turn should reach inference with its prepared step")?;
            test.codex.submit(Op::Interrupt).await?;
        }
        core_test_support::wait_for_event(&test.codex, |event| {
            if hook_event == "Interrupt" {
                matches!(event, EventMsg::TurnAborted(_))
            } else {
                matches!(event, EventMsg::TurnComplete(_))
            }
        })
        .await;
        if !disabled {
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                while hook_calls.load(Ordering::SeqCst) == 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .context("V2 cleanup hook should run")?;
        } else {
            // Cleanup is asynchronous; turn completion alone cannot prove disablement.
            assert!(
                tokio::time::timeout(std::time::Duration::from_secs(1), async {
                    while hook_calls.load(Ordering::SeqCst) == 1 {
                        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                    }
                })
                .await
                .is_err(),
                "disabled cleanup hook must remain silent"
            );
        }
        assert_eq!(hook_calls.load(Ordering::SeqCst), 1);
    }
    let requests = executor.requests.lock().await;
    assert!(
        requests
            .iter()
            .any(|request| request["method"] == "capabilities/discoverV2")
    );
    assert!(
        !requests
            .iter()
            .any(|request| request["method"] == "capabilityRoots/discoverV1")
    );
    Ok(())
}
