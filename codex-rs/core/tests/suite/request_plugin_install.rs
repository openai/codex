#![allow(clippy::unwrap_used)]

use anyhow::Context;
use anyhow::Result;
use codex_config::types::ToolSuggestDisabledTool;
use codex_config::types::ToolSuggestDiscoverable;
use codex_config::types::ToolSuggestDiscoverableType;
use codex_connectors::ConnectorDirectoryCacheContext;
use codex_connectors::ConnectorDirectoryCacheKey;
use codex_core::NewThread;
use codex_core::StartThreadOptions;
use codex_core::TurnInputRequest;
use codex_core::config::Config;
use codex_core_plugins::startup_sync::curated_plugins_repo_path;
use codex_extension_api::ExtensionFuture;
use codex_extension_api::ExtensionRegistryBuilder;
use codex_extension_api::McpServerContribution;
use codex_extension_api::McpServerContributionContext;
use codex_extension_api::McpServerContributor;
use codex_features::Feature;
use codex_login::CodexAuth;
use codex_models_manager::bundled_models_response;
use codex_protocol::approvals::ElicitationAction;
use codex_protocol::approvals::ElicitationRequest;
use codex_protocol::approvals::ElicitationRequestEvent;
use codex_protocol::config_types::CollaborationMode;
use codex_protocol::config_types::ModeKind;
use codex_protocol::config_types::Settings;
use codex_protocol::models::PermissionProfile;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use codex_protocol::protocol::ThreadSettingsOverrides;
use codex_protocol::user_input::UserInput;
use codex_utils_path_uri::PathUri;
use core_test_support::apps_test_server::AppsTestServer;
use core_test_support::context_snapshot;
use core_test_support::context_snapshot::ContextSnapshotOptions;
use core_test_support::responses::ev_assistant_message;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_function_call;
use core_test_support::responses::ev_response_created;
use core_test_support::responses::mount_sse_once;
use core_test_support::responses::mount_sse_sequence;
use core_test_support::responses::sse;
use core_test_support::responses::start_mock_server;
use core_test_support::skip_if_no_network;
use core_test_support::skip_if_wine_exec;
use core_test_support::test_codex::TestCodex;
use core_test_support::test_codex::test_codex;
use core_test_support::test_codex::turn_permission_fields;
use core_test_support::wait_for_event;
use core_test_support::wait_for_event_match;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;
use tempfile::TempDir;
use test_case::test_case;
use tokio::sync::Notify;
use wiremock::Mock;
use wiremock::MockGuard;
use wiremock::MockServer;
use wiremock::ResponseTemplate;
use wiremock::matchers::method;
use wiremock::matchers::path;
use wiremock::matchers::query_param;

use super::rmcp_client::remote_aware_environment_id;
use super::rmcp_client::remote_aware_stdio_server_bin;

#[path = "request_plugin_install_runtime_auth.rs"]
mod runtime_auth_tests;

#[path = "request_plugin_install_skills.rs"]
mod skills_tests;

const TOOL_SEARCH_TOOL_NAME: &str = "tool_search";
const LIST_AVAILABLE_PLUGINS_TO_INSTALL_TOOL_NAME: &str = "list_available_plugins_to_install";
const REQUEST_PLUGIN_INSTALL_TOOL_NAME: &str = "request_plugin_install";
const DISCOVERABLE_GMAIL_ID: &str = "connector_68df038e0ba48191908c8434991bbac2";
const REMOTE_CALENDAR_PLUGIN_CONFIG_ID: &str = "calendar@openai-curated-remote";
const REMOTE_CALENDAR_PLUGIN_ID: &str = "plugin_calendar";
const CALENDAR_CONNECTOR_ID: &str = "calendar";
const CALENDAR_NAMESPACE: &str = "mcp__codex_apps__calendar";
const CALENDAR_CREATE_EVENT_TOOL: &str = "_create_event";
const STEP_PREPARATION_MCP_SERVER: &str = "step_preparation";

struct StartupMcpBarrier {
    block_next: AtomicBool,
    entered: Notify,
    release: Notify,
}

impl McpServerContributor<Config> for StartupMcpBarrier {
    fn id(&self) -> &'static str {
        "startup_recommendation_barrier"
    }

    fn contribute<'a>(
        &'a self,
        _context: McpServerContributionContext<'a, Config>,
    ) -> ExtensionFuture<'a, Vec<McpServerContribution>> {
        Box::pin(async move {
            if self.block_next.swap(false, Ordering::SeqCst) {
                self.entered.notify_one();
                self.release.notified().await;
            }
            Vec::new()
        })
    }
}

fn tool_names(body: &Value) -> Vec<String> {
    body.get("tools")
        .and_then(Value::as_array)
        .map(|tools| {
            tools
                .iter()
                .filter_map(|tool| {
                    tool.get("name")
                        .or_else(|| tool.get("type"))
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .collect()
        })
        .unwrap_or_default()
}

fn configure_apps_without_search_tool(config: &mut Config, apps_base_url: &str) {
    for feature in [
        Feature::Apps,
        Feature::Plugins,
        Feature::RemotePlugin,
        Feature::ToolSuggest,
    ] {
        config
            .features
            .enable(feature)
            .expect("test config should allow feature update");
    }
    let mut model_catalog = bundled_models_response()
        .unwrap_or_else(|err| panic!("bundled models.json should parse: {err}"));
    let model = model_catalog
        .models
        .iter_mut()
        .find(|model| model.slug == "gpt-5.5")
        .expect("gpt-5.5 exists in bundled models.json");
    config.chatgpt_base_url = apps_base_url.to_string();
    config.model = Some("gpt-5.5".to_string());
    config.tool_suggest.discoverables = vec![ToolSuggestDiscoverable {
        kind: ToolSuggestDiscoverableType::Connector,
        id: DISCOVERABLE_GMAIL_ID.to_string(),
    }];
    model.supports_search_tool = false;
    config.model_catalog = Some(model_catalog);
}

async fn mount_recommendations(server: &wiremock::MockServer, response: ResponseTemplate) {
    Mock::given(method("GET"))
        .and(path("/ps/plugins/suggested/codex"))
        .and(query_param("scope", "GLOBAL"))
        .respond_with(response)
        .mount(server)
        .await;
}

async fn wait_for_startup_recommendations(server: &MockServer) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if server
                .received_requests()
                .await
                .unwrap_or_default()
                .iter()
                .any(|request| request.url.path() == "/ps/plugins/suggested/codex")
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .context("session startup should request recommendations before the first turn")
}

fn assert_legacy_tools(body: &Value) {
    let tools = tool_names(body);
    assert!(!tools.iter().any(|name| name == TOOL_SEARCH_TOOL_NAME));
    assert!(
        tools
            .iter()
            .any(|name| name == LIST_AVAILABLE_PLUGINS_TO_INSTALL_TOOL_NAME),
        "legacy mode should expose {LIST_AVAILABLE_PLUGINS_TO_INSTALL_TOOL_NAME}: {tools:?}"
    );
    assert!(
        tools
            .iter()
            .any(|name| name == REQUEST_PLUGIN_INSTALL_TOOL_NAME),
        "legacy mode should expose {REQUEST_PLUGIN_INSTALL_TOOL_NAME}: {tools:?}"
    );
}

async fn build_test(
    server: &wiremock::MockServer,
    apps_server: &AppsTestServer,
) -> Result<TestCodex> {
    let mut builder = test_codex()
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_config({
            let apps_base_url = apps_server.chatgpt_base_url.clone();
            move |config| {
                config
                    .permissions
                    .set_permission_profile(PermissionProfile::Disabled)
                    .expect("test config should allow disabled permissions");
                configure_apps_without_search_tool(config, apps_base_url.as_str());
            }
        });
    builder.build_with_auto_env(server).await
}

async fn build_gated_step_preparation_test(
    server: &MockServer,
    apps_server: &AppsTestServer,
) -> Result<TestCodex> {
    let command = remote_aware_stdio_server_bin()?;
    let environment_id = remote_aware_environment_id();
    let apps_base_url = apps_server.chatgpt_base_url.clone();
    let mut builder = test_codex()
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_config(move |config| {
            config
                .permissions
                .set_permission_profile(PermissionProfile::Disabled)
                .expect("test config should allow disabled permissions");
            configure_apps_without_search_tool(config, apps_base_url.as_str());

            let barrier_file = config.cwd.join("allow-step-preparation-initialize");
            let pid_file = config.cwd.join("step-preparation.pid");
            let mut servers = config.mcp_servers.get().clone();
            servers.insert(
                STEP_PREPARATION_MCP_SERVER.to_string(),
                serde_json::from_value(json!({
                    "command": command.clone(),
                    "environment_id": environment_id.clone(),
                    "cwd": config.cwd,
                    "env": {
                        "MCP_TEST_INITIALIZE_BARRIER_FILE": barrier_file,
                        "MCP_TEST_PID_FILE": pid_file,
                    },
                    "enabled_tools": ["echo"],
                    "startup_timeout_sec": 10,
                }))
                .expect("test MCP server configuration"),
            );
            config
                .mcp_servers
                .set(servers)
                .expect("test config should allow MCP servers");
        });
    builder.build_with_auto_env(server).await
}

async fn start_gated_step_preparation(test: &TestCodex, server: &MockServer) -> Result<PathUri> {
    // Settle startup work before clearing its cache so these tests still exercise
    // a fresh recommendation fetch alongside first-turn MCP discovery.
    wait_for_startup_recommendations(server).await?;
    let plugins_manager = test.thread_manager.plugins_manager();
    let auth = test.thread_manager.auth_manager().auth().await;
    plugins_manager
        .recommended_plugins_mode_for_config(&test.config.plugins_config_input(), auth.as_ref())
        .await;
    plugins_manager.clear_recommended_plugins_cache();
    let prior_recommendation_count = server
        .received_requests()
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|request| request.url.path() == "/ps/plugins/suggested/codex")
        .count();
    let (sandbox_policy, permission_profile) =
        turn_permission_fields(PermissionProfile::Disabled, test.config.cwd.as_path());
    test.codex
        .start_or_steer_turn(
            TurnInputRequest::user_input(vec![UserInput::Text {
                text: "prepare MCP and plugin recommendations".to_string(),
                text_elements: Vec::new(),
            }])
            .with_thread_settings(ThreadSettingsOverrides {
                approval_policy: Some(AskForApproval::Never),
                sandbox_policy: Some(sandbox_policy),
                permission_profile,
                ..Default::default()
            }),
        )
        .await?;

    let fs = test.fs();
    let pid_file = PathUri::from_host_native_path(test.config.cwd.join("step-preparation.pid"))?;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let mcp_started = fs
                .read_file_text(&pid_file, Default::default(), /*sandbox*/ None)
                .await
                .is_ok_and(|pid| !pid.trim().is_empty());
            let recommendation_count = server
                .received_requests()
                .await
                .unwrap_or_default()
                .into_iter()
                .filter(|request| request.url.path() == "/ps/plugins/suggested/codex")
                .count();
            if mcp_started && recommendation_count > prior_recommendation_count {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .context("MCP startup and plugin recommendations should begin before MCP is released")?;

    PathUri::from_host_native_path(test.config.cwd.join("allow-step-preparation-initialize"))
        .map_err(Into::into)
}

async fn start_install_turn(test: &TestCodex, prompt: &str) -> Result<ElicitationRequestEvent> {
    let (sandbox_policy, permission_profile) =
        turn_permission_fields(PermissionProfile::Disabled, test.config.cwd.as_path());
    test.codex
        .start_or_steer_turn(
            TurnInputRequest::user_input(vec![UserInput::Text {
                text: prompt.to_string(),
                text_elements: Vec::new(),
            }])
            .with_thread_settings(ThreadSettingsOverrides {
                approval_policy: Some(AskForApproval::Never),
                sandbox_policy: Some(sandbox_policy),
                permission_profile,
                collaboration_mode: Some(CollaborationMode {
                    mode: ModeKind::Default,
                    settings: Settings {
                        model: test.session_configured.model.clone(),
                        reasoning_effort: None,
                        developer_instructions: None,
                    },
                }),
                ..Default::default()
            }),
        )
        .await?;

    Ok(wait_for_event_match(&test.codex, |event| match event {
        EventMsg::ElicitationRequest(request) => Some(request.clone()),
        _ => None,
    })
    .await)
}

async fn resolve_install_elicitation(
    test: &TestCodex,
    elicitation: ElicitationRequestEvent,
    decision: ElicitationAction,
) -> Result<()> {
    test.codex
        .submit(Op::ResolveElicitation {
            server_name: elicitation.server_name,
            request_id: elicitation.id,
            decision,
            content: None,
            meta: None,
        })
        .await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    Ok(())
}

async fn mount_remote_calendar_recommendation(
    server: &wiremock::MockServer,
    installed: Arc<AtomicBool>,
) {
    Mock::given(method("GET"))
        .and(path("/ps/plugins/suggested/codex"))
        .and(query_param("scope", "GLOBAL"))
        .and(query_param("includeInstalled", "false"))
        .respond_with(move |_: &wiremock::Request| {
            let plugins = if installed.load(Ordering::SeqCst) {
                json!([])
            } else {
                json!([{
                    "id": REMOTE_CALENDAR_PLUGIN_ID,
                    "name": "calendar",
                    "display_name": "Calendar"
                }])
            };
            ResponseTemplate::new(200).set_body_json(json!({ "enabled": true, "plugins": plugins }))
        })
        .expect(2)
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/ps/plugins/{REMOTE_CALENDAR_PLUGIN_ID}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": REMOTE_CALENDAR_PLUGIN_ID,
            "name": "calendar",
            "scope": "GLOBAL",
            "status": "ENABLED",
            "installation_policy": "AVAILABLE",
            "authentication_policy": "ON_USE",
            "release": {
                "display_name": "Calendar",
                "description": "Manage calendar events.",
                "app_ids": [CALENDAR_CONNECTOR_ID],
                "interface": {}
            }
        })))
        .expect(1)
        .mount(server)
        .await;
}

fn remote_installed_plugins_response(plugins: Vec<Value>) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "plugins": plugins,
        "pagination": {
            "next_page_token": null
        }
    }))
}

async fn mount_empty_remote_installed_plugins(server: &wiremock::MockServer) -> MockGuard {
    Mock::given(method("GET"))
        .and(path("/ps/plugins/installed"))
        .respond_with(remote_installed_plugins_response(Vec::new()))
        .mount_as_scoped(server)
        .await
}

async fn mount_remote_calendar_installed_plugins(server: &wiremock::MockServer) {
    Mock::given(method("GET"))
        .and(path("/ps/plugins/installed"))
        .respond_with(remote_installed_plugins_response(vec![json!({
            "id": REMOTE_CALENDAR_PLUGIN_ID,
            "name": "calendar",
            "scope": "GLOBAL",
            "status": "ENABLED",
            "installation_policy": "AVAILABLE",
            "authentication_policy": "ON_USE",
            "release": {
                "display_name": "Calendar",
                "description": "Manage calendar events.",
                "interface": {}
            },
            "enabled": true
        })]))
        .expect(1..)
        .with_priority(1)
        .mount(server)
        .await;
}

#[test_case(Feature::ToolSuggest, None; "tool suggest")]
#[test_case(Feature::RecommendedPlugins, None; "recommended plugins")]
#[test_case(Feature::RecommendedPlugins, Some(Feature::Apps); "apps disabled")]
#[test_case(Feature::RecommendedPlugins, Some(Feature::Plugins); "plugins disabled")]
#[test_case(Feature::RecommendedPlugins, Some(Feature::RemotePlugin); "remote plugins disabled")]
#[test_case(Feature::RecommendedPlugins, Some(Feature::RecommendedPlugins); "recommendations disabled")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn startup_recommendations_use_developer_message(
    feature: Feature,
    disabled_feature: Option<Feature>,
) -> Result<()> {
    skip_if_no_network!(Ok(()));

    let expect_recommendations = disabled_feature.is_none();
    let server = start_mock_server().await;
    let apps_server = AppsTestServer::mount(&server).await?;
    let recommendation_started = Arc::new(Notify::new());
    let started = Arc::clone(&recommendation_started);
    let response = ResponseTemplate::new(200).set_body_json(json!({
        "enabled": true,
        "plugins": [{
            "id": "plugin_github",
            "name": "github",
            "display_name": "GitHub"
        }]
    }));
    Mock::given(method("GET"))
        .and(path("/ps/plugins/suggested/codex"))
        .respond_with(move |_: &wiremock::Request| {
            started.notify_one();
            response.clone()
        })
        .expect(u64::from(expect_recommendations))
        .mount(&server)
        .await;
    let model_response = mount_sse_once(
        &server,
        sse(vec![
            ev_response_created("startup-recommendations"),
            ev_assistant_message("startup-recommendations-message", "done"),
            ev_completed("startup-recommendations"),
        ]),
    )
    .await;
    let barrier = Arc::new(StartupMcpBarrier {
        block_next: AtomicBool::new(true),
        entered: Notify::new(),
        release: Notify::new(),
    });
    let mut extensions = ExtensionRegistryBuilder::<Config>::new();
    extensions.mcp_server_contributor(barrier.clone());
    let mut builder = test_codex()
        .with_extensions(Arc::new(extensions.build()))
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_config(move |config| {
            configure_apps_without_search_tool(config, &apps_server.chatgpt_base_url);
            config.model_provider.supports_websockets = false;
            for suggestion_feature in [Feature::ToolSuggest, Feature::RecommendedPlugins] {
                config
                    .features
                    .disable(suggestion_feature)
                    .expect("test config should allow feature update");
            }
            config
                .features
                .enable(feature)
                .expect("test config should allow feature update");
            if let Some(disabled_feature) = disabled_feature {
                config
                    .features
                    .disable(disabled_feature)
                    .expect("test config should allow feature update");
            }
        });
    let startup = builder.build_with_auto_env(&server);
    tokio::pin!(startup);

    tokio::select! {
        result = &mut startup => {
            result?;
            anyhow::bail!("session startup should remain blocked in MCP configuration");
        }
        _ = barrier.entered.notified() => {}
    }
    if expect_recommendations {
        tokio::time::timeout(Duration::from_secs(5), recommendation_started.notified())
            .await
            .context("recommendations must start before MCP configuration is released")?;
    }
    assert!(futures::poll!(&mut startup).is_pending());
    assert!(model_response.requests().is_empty());
    barrier.release.notify_one();
    let test = startup.await?;

    test.submit_turn("suggest a plugin").await?;

    if feature == Feature::RecommendedPlugins && disabled_feature.is_none() {
        insta::assert_snapshot!(
            "startup_recommendations_developer_context",
            context_snapshot::format_request_history_snapshot(
                "Startup recommendations share the developer message with other context.",
                &model_response.requests(),
                &ContextSnapshotOptions::default().rewrite_known_segments(),
            )
        );
    }

    let request = model_response.single_request();
    let developer_context = request.message_input_texts("developer").join("\n");
    assert_eq!(
        developer_context.contains("<recommended_plugins>"),
        expect_recommendations,
    );
    assert_eq!(
        developer_context.contains("- GitHub (github@openai-curated-remote)"),
        expect_recommendations,
    );
    if expect_recommendations {
        let developer_messages = request.message_input_text_groups("developer");
        let recommendation_message = developer_messages
            .iter()
            .find(|message| {
                message
                    .iter()
                    .any(|text| text.starts_with("<recommended_plugins>"))
            })
            .expect("developer message with recommendations");
        assert!(
            recommendation_message
                .iter()
                .any(|text| text.starts_with("<permissions instructions>")),
            "recommendations should share the developer message with other context"
        );
        assert_eq!(
            recommendation_message.last().map(String::as_str),
            Some(concat!(
                "<recommended_plugins>\n",
                "Here is a list of plugins that are available but not installed.\n\n",
                "- GitHub (github@openai-curated-remote)\n",
                "</recommended_plugins>",
            ))
        );
    }
    let tools = tool_names(&request.body_json());
    assert_eq!(
        tools
            .iter()
            .any(|name| name == REQUEST_PLUGIN_INSTALL_TOOL_NAME),
        expect_recommendations && feature == Feature::ToolSuggest,
    );
    test.codex.shutdown_and_wait().await?;
    server.verify().await;
    Ok(())
}

#[test_case("custom"; "custom")]
#[test_case("absent"; "absent")]
#[test_case("null"; "null")]
#[test_case("empty"; "empty")]
#[test_case("blank"; "blank")]
#[test_case("oversized"; "oversized")]
#[test_case("disabled"; "disabled")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn catalog_plugin_recommendations_use_receiving_model(case: &str) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let apps = AppsTestServer::mount(&server).await?;
    mount_recommendations(
        &server,
        ResponseTemplate::new(200).set_body_json(json!({
            "enabled": true,
            "plugins": [{"id": "plugin_github", "name": "github", "display_name": "GitHub"}],
        })),
    )
    .await;
    let custom = "  Catalog recommendations: {{literal}}.\r\n";
    let recommendations = match case {
        "custom" | "disabled" => json!({"intro": custom}),
        "absent" => json!({}),
        "null" => json!({"intro": null}),
        "empty" => json!({"intro": ""}),
        "blank" => json!({"intro": " \n"}),
        "oversized" => json!({"intro": "x".repeat(501)}),
        _ => unreachable!("declared test case"),
    };
    let enabled = case != "disabled";
    let test = test_codex()
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_config(move |config| {
            configure_apps_without_search_tool(config, &apps.chatgpt_base_url);
            config.features.disable(Feature::ToolSuggest).unwrap();
            config
                .features
                .set_enabled(Feature::RecommendedPlugins, enabled)
                .unwrap();
            let catalog = config.model_catalog.as_mut().unwrap();
            let startup_model = catalog
                .models
                .iter_mut()
                .find(|model| model.slug == "gpt-5.5")
                .unwrap();
            startup_model.model_messages = Some(serde_json::from_value(json!({
                "plugins": {"recommendations": {"intro": "Stale startup model recommendations."}},
            })).unwrap());
            let mut receiving_model = startup_model.clone();
            receiving_model.slug = "recommendations-receiving".to_string();
            receiving_model.model_messages = Some(
                serde_json::from_value(json!({
                    "plugins": {"recommendations": recommendations},
                }))
                .unwrap(),
            );
            catalog.models.push(receiving_model);
        })
        .build_with_auto_env(&server)
        .await?;
    let mock = mount_sse_sequence(
        &server,
        vec![
            sse(vec![ev_completed("recommendations-first")]),
            sse(vec![ev_completed("recommendations-followup")]),
        ],
    )
    .await;
    test.codex
        .start_or_steer_turn(
            TurnInputRequest::user_input(vec![UserInput::Text {
                text: "Suggest a plugin for this task.".to_string(),
                text_elements: Vec::new(),
            }])
            .with_thread_settings(ThreadSettingsOverrides {
                model: Some("recommendations-receiving".to_string()),
                ..Default::default()
            }),
        )
        .await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    test.submit_text_turn("Continue with the same recommendations.")
        .await?;
    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    let expected_intro = if case == "custom" {
        custom
    } else {
        "Here is a list of plugins that are available but not installed."
    };
    let expected = if enabled {
        vec![format!(
            "<recommended_plugins>\n{expected_intro}\n\n- GitHub (github@openai-curated-remote)\n</recommended_plugins>"
        )]
    } else {
        Vec::new()
    };
    for request in &requests {
        assert_eq!(
            request.body_json()["model"],
            json!("recommendations-receiving")
        );
        let actual = request
            .message_input_texts("developer")
            .into_iter()
            .filter(|text| text.starts_with("<recommended_plugins>"))
            .collect::<Vec<_>>();
        assert_eq!(
            actual, expected,
            "the receiving model owns wording; runtime recommendation identities remain unchanged and appear once"
        );
        assert!(!request.body_contains_text("Stale startup model recommendations."));
        assert!(
            !request
                .message_input_texts("user")
                .iter()
                .any(|text| text.contains("<recommended_plugins>"))
        );
    }
    insta::assert_snapshot!(
        format!("catalog_plugin_recommendations_{case}"),
        context_snapshot::format_request_history_snapshot(
            "The first receiving model controls recommendation wording without changing feature eligibility, developer role, runtime plugin identities or retained-history deduplication.",
            &requests,
            &ContextSnapshotOptions::default()
                .rewrite_known_segments()
                .include_request_settings(),
        )
    );
    test.codex.shutdown_and_wait().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_discovery_overlaps_endpoint_plugin_recommendations() -> Result<()> {
    skip_if_wine_exec!(
        Ok(()),
        "requires a Windows test_stdio_server in the Wine-exec environment"
    );
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let apps_server = AppsTestServer::mount(&server).await?;
    mount_recommendations(
        &server,
        ResponseTemplate::new(200).set_body_json(json!({
            "enabled": true,
            "plugins": [{
                "id": "plugin_github",
                "name": "github",
                "display_name": "GitHub"
            }]
        })),
    )
    .await;
    let response = mount_sse_once(
        &server,
        sse(vec![
            ev_response_created("concurrent-endpoint"),
            ev_assistant_message("endpoint-message", "done"),
            ev_completed("concurrent-endpoint"),
        ]),
    )
    .await;
    let test = build_gated_step_preparation_test(&server, &apps_server).await?;

    let barrier = start_gated_step_preparation(&test, &server).await?;
    assert!(
        response.requests().is_empty(),
        "sampling should wait for the complete MCP catalog"
    );
    // Change the shared catalog after the step's recommendation request, while MCP is blocked.
    Mock::given(method("GET"))
        .and(path("/ps/plugins/suggested/codex"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "enabled": true, "plugins": []
        })))
        .with_priority(1)
        .mount(&server)
        .await;
    test.thread_manager
        .plugins_manager()
        .clear_recommended_plugins_cache();
    test.fs()
        .write_file(
            &barrier,
            b"ready".to_vec(),
            Default::default(),
            /*sandbox*/ None,
        )
        .await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;

    let request = response.single_request();
    assert!(
        request
            .message_input_texts("developer")
            .join("\n")
            .contains("github@openai-curated-remote"),
        "the completed request should preserve endpoint recommendations"
    );
    assert!(
        tool_names(&request.body_json())
            .iter()
            .any(|name| name == REQUEST_PLUGIN_INSTALL_TOOL_NAME)
    );
    assert!(
        request
            .tool_by_name("mcp__step_preparation", "echo")
            .is_some(),
        "the completed request should expose the live gated MCP tool"
    );

    test.codex.shutdown_and_wait().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupting_concurrent_step_preparation_prevents_sampling() -> Result<()> {
    skip_if_wine_exec!(
        Ok(()),
        "requires a Windows test_stdio_server in the Wine-exec environment"
    );
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let apps_server = AppsTestServer::mount(&server).await?;
    mount_recommendations(
        &server,
        ResponseTemplate::new(200).set_body_json(json!({"enabled": true, "plugins": []})),
    )
    .await;
    let response = mount_sse_once(
        &server,
        sse(vec![
            ev_response_created("cancelled-step-preparation"),
            ev_assistant_message("cancelled-message", "unexpected"),
            ev_completed("cancelled-step-preparation"),
        ]),
    )
    .await;
    let test = build_gated_step_preparation_test(&server, &apps_server).await?;

    let barrier = start_gated_step_preparation(&test, &server).await?;
    assert!(response.requests().is_empty());
    test.codex.submit(Op::Interrupt).await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnAborted(_))
    })
    .await;
    assert!(
        response.requests().is_empty(),
        "cancelling concurrent step preparation must prevent model sampling"
    );

    test.fs()
        .write_file(
            &barrier,
            b"ready".to_vec(),
            Default::default(),
            /*sandbox*/ None,
        )
        .await?;
    test.codex.shutdown_and_wait().await?;
    assert!(
        response.requests().is_empty(),
        "releasing the cancelled MCP startup must not revive the aborted turn"
    );
    Ok(())
}

#[test_case(ResponseTemplate::new(200).set_body_json(json!({"enabled": false, "plugins": []})); "endpoint disabled")]
#[test_case(ResponseTemplate::new(503); "fetch failure")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unavailable_recommendations_preserve_legacy_workflow(
    response: ResponseTemplate,
) -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let apps_server = AppsTestServer::mount(&server).await?;
    mount_recommendations(&server, response).await;
    let call_id = "list-installable-tools";
    let mock = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_response_created("resp-1"),
                ev_function_call(call_id, LIST_AVAILABLE_PLUGINS_TO_INSTALL_TOOL_NAME, "{}"),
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
    let auth = CodexAuth::create_dummy_chatgpt_auth_for_testing();
    let mut builder = test_codex()
        .with_auth(auth.clone())
        .with_pre_build_hook(|home| {
            std::fs::write(
                home.join("config.toml"),
                "[apps.calendar]\nenabled = false\n",
            )
            .expect("write disabled calendar app");
        })
        .with_config(move |config| {
            configure_apps_without_search_tool(config, &apps_server.chatgpt_base_url);
            config.tool_suggest.discoverables.extend(
                [CALENDAR_CONNECTOR_ID, "connector_missing"].map(|id| ToolSuggestDiscoverable {
                    kind: ToolSuggestDiscoverableType::Connector,
                    id: id.to_string(),
                }),
            );
        });
    let test = builder.build_with_auto_env(&server).await?;
    let cache_key = ConnectorDirectoryCacheKey::new(
        server.uri(),
        auth.get_account_id(),
        auth.get_chatgpt_user_id(),
        auth.is_workspace_account(),
    );
    let client = codex_login::default_client::create_client();
    codex_connectors::list_all_connectors_with_options(
        ConnectorDirectoryCacheContext::new(test.home.path().to_path_buf(), cache_key),
        auth.is_workspace_account(),
        /*force_refetch*/ true,
        |path| {
            let request = client.get(format!("{}{path}", server.uri()));
            async move { Ok(request.send().await?.json().await?) }
        },
    )
    .await?;
    test.submit_turn_with_approval_and_permission_profile(
        "list tools",
        AskForApproval::Never,
        PermissionProfile::Disabled,
    )
    .await?;

    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    let request = &requests[0];
    assert!(
        !request
            .message_input_texts("developer")
            .join("\n")
            .contains("<recommended_plugins>")
    );
    assert_legacy_tools(&request.body_json());
    let output = requests[1]
        .function_call_output_text(call_id)
        .expect("list tool output");
    let output: Value = serde_json::from_str(&output)?;
    assert_eq!(
        output["tools"],
        json!([
            {
                "id": DISCOVERABLE_GMAIL_ID,
                "name": "Gmail",
                "description": "Find and summarize email threads.",
                "tool_type": "connector",
                "has_skills": false,
                "mcp_server_names": [],
                "app_connector_ids": []
            },
            {
                "id": "connector_missing",
                "name": "connector_missing",
                "description": null,
                "tool_type": "connector",
                "has_skills": false,
                "mcp_server_names": [],
                "app_connector_ids": []
            }
        ])
    );
    Ok(())
}

#[test_case(false; "legacy connector")]
#[test_case(true; "recommended plugin")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subagent_install_request_returns_root_only_error(
    recommended_plugins_enabled: bool,
) -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let apps_server = AppsTestServer::mount(&server).await?;
    let (recommendations, arguments) = if recommended_plugins_enabled {
        (
            json!({
                "enabled": true,
                "plugins": [{
                    "id": REMOTE_CALENDAR_PLUGIN_ID,
                    "name": "calendar",
                    "display_name": "Calendar"
                }]
            }),
            json!({
                "plugin_id": REMOTE_CALENDAR_PLUGIN_CONFIG_ID,
                "suggest_reason": "Use Calendar for this task"
            }),
        )
    } else {
        (
            json!({"enabled": false, "plugins": []}),
            json!({
                "tool_type": "connector",
                "action_type": "install",
                "tool_id": DISCOVERABLE_GMAIL_ID,
                "suggest_reason": "Use Gmail for this task"
            }),
        )
    };
    mount_recommendations(
        &server,
        ResponseTemplate::new(200).set_body_json(recommendations),
    )
    .await;
    let call_id = "subagent-plugin-install";
    let mock = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_response_created("resp-1"),
                ev_function_call(
                    call_id,
                    REQUEST_PLUGIN_INSTALL_TOOL_NAME,
                    &arguments.to_string(),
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
    let test = build_test(&server, &apps_server).await?;
    let NewThread {
        thread: subagent, ..
    } = test
        .thread_manager
        .start_thread(StartThreadOptions {
            session_source: Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id: test.session_configured.thread_id,
                depth: 1,
                agent_path: None,
                agent_nickname: None,
                agent_role: None,
            })),
            ..StartThreadOptions::new(test.config.clone())
        })
        .await?;
    subagent
        .start_or_steer_turn(
            TurnInputRequest::user_input(vec![UserInput::Text {
                text: "Use the requested integration.".to_string(),
                text_elements: Vec::new(),
            }])
            .with_thread_settings(ThreadSettingsOverrides {
                approval_policy: Some(AskForApproval::Never),
                permission_profile: Some(PermissionProfile::Disabled),
                ..Default::default()
            }),
        )
        .await?;
    wait_for_event(&subagent, |event| {
        assert!(
            !matches!(event, EventMsg::ElicitationRequest(_)),
            "subagents must not request plugin installation"
        );
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;

    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[1].function_call_output_text(call_id).as_deref(),
        Some("request_plugin_install can only be used by the root thread")
    );
    subagent.shutdown_and_wait().await?;
    test.codex.shutdown_and_wait().await?;
    Ok(())
}

#[test_case(true; "enabled plugin skill")]
#[test_case(false; "disabled plugin skill")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_plugin_skill_availability_reaches_tool_suggestion_candidates(
    skill_enabled: bool,
) -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let apps_server = AppsTestServer::mount(&server).await?;
    let codex_home = Arc::new(TempDir::new()?);
    let curated_root = curated_plugins_repo_path(codex_home.path());
    let plugin_root = curated_root.join("plugins/sample");
    std::fs::create_dir_all(curated_root.join(".agents/plugins"))?;
    std::fs::create_dir_all(plugin_root.join(".codex-plugin"))?;
    std::fs::create_dir_all(plugin_root.join("skills/search"))?;
    std::fs::write(
        curated_root.join(".agents/plugins/marketplace.json"),
        r#"{
  "name": "openai-curated",
  "plugins": [{
    "name": "sample",
    "source": {"source": "local", "path": "./plugins/sample"}
  }]
}"#,
    )?;
    std::fs::write(
        plugin_root.join(".codex-plugin/plugin.json"),
        r#"{"name":"sample","description":"Search sample data"}"#,
    )?;
    std::fs::write(
        plugin_root.join("skills/search/SKILL.md"),
        "---\nname: search\ndescription: Search sample data\n---\n",
    )?;
    std::fs::write(
        codex_home.path().join("config.toml"),
        format!(
            "[features]\nplugins = true\n\n[[skills.config]]\nname = \"sample:search\"\nenabled = {skill_enabled}\n"
        ),
    )?;

    let call_id = "list-skill-backed-plugin-candidates";
    let mock = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_response_created("resp-1"),
                ev_function_call(call_id, LIST_AVAILABLE_PLUGINS_TO_INSTALL_TOOL_NAME, "{}"),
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
    let mut builder = test_codex()
        .with_home(codex_home)
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_config({
            let apps_base_url = apps_server.chatgpt_base_url.clone();
            move |config| {
                config
                    .permissions
                    .set_permission_profile(PermissionProfile::Disabled)
                    .expect("test config should allow disabled permissions");
                configure_apps_without_search_tool(config, apps_base_url.as_str());
                config
                    .features
                    .disable(Feature::RemotePlugin)
                    .expect("test config should allow local plugin suggestions");
                config.tool_suggest.discoverables = vec![ToolSuggestDiscoverable {
                    kind: ToolSuggestDiscoverableType::Plugin,
                    id: "sample@openai-curated".to_string(),
                }];
            }
        });
    let test = builder.build_with_auto_env(&server).await?;
    test.submit_turn_with_approval_and_permission_profile(
        "list available plugins",
        AskForApproval::Never,
        PermissionProfile::Disabled,
    )
    .await?;

    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    assert_legacy_tools(&requests[0].body_json());
    let output: Value = serde_json::from_str(
        &requests[1]
            .function_call_output_text(call_id)
            .expect("list tool output"),
    )?;
    assert_eq!(
        output,
        json!({
            "tools": [{
                "id": "sample@openai-curated",
                "name": "sample",
                "description": "Search sample data",
                "tool_type": "plugin",
                "has_skills": skill_enabled,
                "mcp_server_names": [],
                "app_connector_ids": []
            }]
        })
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn endpoint_mode_injects_candidates_hides_list_and_rejects_invented_ids() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let apps_server = AppsTestServer::mount(&server).await?;
    mount_recommendations(
        &server,
        ResponseTemplate::new(200).set_body_json(json!({
            "enabled": true,
            "plugins": [
                {
                    "id": "plugin_google_calendar",
                    "name": "google-calendar",
                    "display_name": "Google Calendar"
                },
                {
                    "id": "plugin_github",
                    "name": "github",
                    "display_name": "GitHub"
                }
            ]
        })),
    )
    .await;
    let call_id = "invented-plugin";
    let mock = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_response_created("resp-1"),
                ev_function_call(
                    call_id,
                    REQUEST_PLUGIN_INSTALL_TOOL_NAME,
                    &serde_json::to_string(&json!({
                        "plugin_id": "invented@openai-curated-remote",
                        "suggest_reason": "Try this"
                    }))?,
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
    let test = build_test(&server, &apps_server).await?;

    test.submit_turn("suggest a plugin").await?;

    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    for request in &requests {
        let recommendations = request
            .message_input_texts("developer")
            .into_iter()
            .filter(|text| text.starts_with("<recommended_plugins>"))
            .collect::<Vec<_>>();
        assert_eq!(
            recommendations,
            vec![concat!(
                "<recommended_plugins>\n",
                "Here is a list of plugins that are available but not installed.\n\n",
                "- GitHub (github@openai-curated-remote)\n",
                "- Google Calendar (google-calendar@openai-curated-remote)\n",
                "</recommended_plugins>",
            )]
        );
    }
    let body = requests[0].body_json();
    let tools = tool_names(&body);
    assert!(
        !tools
            .iter()
            .any(|name| name == LIST_AVAILABLE_PLUGINS_TO_INSTALL_TOOL_NAME)
    );
    assert!(
        tools
            .iter()
            .any(|name| name == REQUEST_PLUGIN_INSTALL_TOOL_NAME)
    );
    let output = requests[1]
        .function_call_output_text(call_id)
        .expect("request tool output");
    assert!(output.contains("<recommended_plugins> list"));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn endpoint_recommendation_hydrates_install_identity_after_selection() -> Result<()> {
    skip_if_no_network!(Ok(()));

    run_remote_plugin_install_metadata_case().await
}

async fn run_remote_plugin_install_metadata_case() -> Result<()> {
    const REMOTE_PLUGIN_ID: &str = "plugin_connector_github";
    const APP_CONNECTOR_ID: &str = "connector_github";

    let server = start_mock_server().await;
    let apps_server = AppsTestServer::mount(&server).await?;
    mount_recommendations(
        &server,
        ResponseTemplate::new(200).set_body_json(json!({
            "enabled": true,
            "plugins": [{
                "id": REMOTE_PLUGIN_ID,
                "name": "github",
                "display_name": "GitHub"
            }]
        })),
    )
    .await;
    Mock::given(method("GET"))
        .and(path(format!("/ps/plugins/{REMOTE_PLUGIN_ID}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": REMOTE_PLUGIN_ID,
            "name": "github",
            "scope": "GLOBAL",
            "status": "ENABLED",
            "installation_policy": "AVAILABLE",
            "authentication_policy": "ON_USE",
            "release": {
                "display_name": "GitHub",
                "description": "Work with GitHub repositories.",
                "app_ids": [APP_CONNECTOR_ID],
                "interface": {}
            }
        })))
        .expect(1)
        .mount(&server)
        .await;
    let call_id = "install-github";
    let mock = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_response_created("resp-1"),
                ev_function_call(
                    call_id,
                    REQUEST_PLUGIN_INSTALL_TOOL_NAME,
                    &serde_json::to_string(&json!({
                        "plugin_id": "github@openai-curated-remote",
                        "suggest_reason": "Use GitHub for this request"
                    }))?,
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
    let test = build_test(&server, &apps_server).await?;
    let elicitation = start_install_turn(&test, "use GitHub").await?;
    let ElicitationRequest::Form {
        meta: Some(meta), ..
    } = &elicitation.request
    else {
        panic!("expected form elicitation metadata");
    };
    assert_eq!(meta["remote_plugin_id"], REMOTE_PLUGIN_ID);
    assert_eq!(meta["app_connector_ids"], json!([APP_CONNECTOR_ID]));

    let deadline = Instant::now() + Duration::from_secs(10);
    let analytics_event = loop {
        let requests = server.received_requests().await.unwrap_or_default();
        if let Some(event) = requests
            .into_iter()
            .filter(|request| request.url.path() == "/codex/analytics-events/events")
            .find_map(|request| {
                let payload: Value = serde_json::from_slice(&request.body).ok()?;
                payload["events"].as_array().and_then(|events| {
                    events
                        .iter()
                        .find(|event| event["event_type"] == "codex_plugin_install_requested")
                        .cloned()
                })
            })
        {
            break event;
        }
        if Instant::now() >= deadline {
            panic!("timed out waiting for plugin install request analytics");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(
        meta["suggestion_id"],
        analytics_event["event_params"]["suggestion_id"]
    );
    let thread_id = analytics_event["event_params"]["thread_id"].clone();
    let turn_id = analytics_event["event_params"]["turn_id"].clone();
    assert_eq!(
        analytics_event,
        json!({
            "event_type": "codex_plugin_install_requested",
            "event_params": {
                "suggestion_id": "request_plugin_install_install-github",
                "plugins": [{
                    "plugin_id": "github@openai-curated-remote",
                    "remote_plugin_id": REMOTE_PLUGIN_ID,
                    "plugin_name": "GitHub",
                    "connector_ids": [APP_CONNECTOR_ID],
                }],
                "source": "endpoint_recommendation",
                "thread_id": thread_id,
                "turn_id": turn_id,
                "model_slug": "gpt-5.5",
                "product_client_id": codex_login::default_client::originator().value,
            }
        })
    );

    resolve_install_elicitation(&test, elicitation, ElicitationAction::Decline).await?;

    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    for request in requests {
        let body = request.body_json().to_string();
        assert!(!body.contains(REMOTE_PLUGIN_ID));
        assert!(!body.contains(APP_CONNECTOR_ID));
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn endpoint_recommendation_skips_unavailable_plugin_elicitation() -> Result<()> {
    skip_if_no_network!(Ok(()));

    const REMOTE_PLUGIN_ID: &str = "plugin_connector_github";

    let server = start_mock_server().await;
    let apps_server = AppsTestServer::mount(&server).await?;
    mount_recommendations(
        &server,
        ResponseTemplate::new(200).set_body_json(json!({
            "enabled": true,
            "plugins": [{
                "id": REMOTE_PLUGIN_ID,
                "name": "github",
                "display_name": "GitHub"
            }]
        })),
    )
    .await;
    Mock::given(method("GET"))
        .and(path(format!("/ps/plugins/{REMOTE_PLUGIN_ID}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": REMOTE_PLUGIN_ID,
            "name": "github",
            "scope": "GLOBAL",
            "status": "DISABLED_BY_ADMIN",
            "installation_policy": "AVAILABLE",
            "authentication_policy": "ON_USE",
            "release": {
                "display_name": "GitHub",
                "description": "Work with GitHub repositories.",
                "app_ids": ["connector_github"],
                "interface": {}
            }
        })))
        .expect(1)
        .mount(&server)
        .await;
    let call_id = "install-unavailable-github";
    let mock = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_response_created("resp-1"),
                ev_function_call(
                    call_id,
                    REQUEST_PLUGIN_INSTALL_TOOL_NAME,
                    &serde_json::to_string(&json!({
                        "plugin_id": "github@openai-curated-remote",
                        "suggest_reason": "Use GitHub for this request"
                    }))?,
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
    let test = build_test(&server, &apps_server).await?;

    test.submit_turn("use GitHub").await?;

    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[1].function_call_output_text(call_id).as_deref(),
        Some("The recommended plugins for this turn are no longer available.")
    );
    Ok(())
}

#[derive(Clone, Copy)]
enum RefreshedAppsTools {
    Available,
    Missing,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_plugin_install_refreshes_plugin_and_apps_tool_caches() -> Result<()> {
    skip_if_no_network!(Ok(()));

    run_remote_plugin_install_refresh_case(RefreshedAppsTools::Available).await?;
    run_remote_plugin_install_refresh_case(RefreshedAppsTools::Missing).await
}

async fn run_remote_plugin_install_refresh_case(refreshed_tools: RefreshedAppsTools) -> Result<()> {
    let server = start_mock_server().await;
    let tools_available = Arc::new(AtomicBool::new(false));
    let apps_server = match refreshed_tools {
        RefreshedAppsTools::Available => {
            AppsTestServer::mount_with_tools_available_when(&server, Arc::clone(&tools_available))
                .await?
        }
        RefreshedAppsTools::Missing => AppsTestServer::mount_without_tools(&server).await?,
    };
    let installed = Arc::new(AtomicBool::new(false));
    mount_remote_calendar_recommendation(&server, Arc::clone(&installed)).await;
    let initial_remote_installed_plugins = mount_empty_remote_installed_plugins(&server).await;

    let install_call_id = "install-calendar";
    let suggest_reason = "Use Calendar for this request";
    let mock = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_response_created("resp-1"),
                ev_function_call(
                    install_call_id,
                    REQUEST_PLUGIN_INSTALL_TOOL_NAME,
                    &serde_json::to_string(&json!({
                        "plugin_id": REMOTE_CALENDAR_PLUGIN_CONFIG_ID,
                        "suggest_reason": suggest_reason
                    }))?,
                ),
                ev_completed("resp-1"),
            ]),
            sse(vec![
                ev_response_created("resp-2"),
                ev_assistant_message("msg-1", "done"),
                ev_completed("resp-2"),
            ]),
            sse(vec![
                ev_response_created("resp-3"),
                ev_assistant_message("msg-2", "catalog still current"),
                ev_completed("resp-3"),
            ]),
        ],
    )
    .await;
    let test = build_test(&server, &apps_server).await?;

    let elicitation = start_install_turn(&test, "use Calendar").await?;
    mount_remote_calendar_installed_plugins(&server).await;
    drop(initial_remote_installed_plugins);
    installed.store(true, Ordering::SeqCst);
    tools_available.store(
        matches!(refreshed_tools, RefreshedAppsTools::Available),
        Ordering::SeqCst,
    );
    resolve_install_elicitation(&test, elicitation, ElicitationAction::Accept).await?;

    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    assert!(
        requests[0]
            .tool_by_name(CALENDAR_NAMESPACE, CALENDAR_CREATE_EVENT_TOOL)
            .is_none(),
        "calendar tool should be absent before the remote install"
    );
    let completed = matches!(refreshed_tools, RefreshedAppsTools::Available);
    assert_eq!(
        serde_json::from_str::<Value>(
            &requests[1]
                .function_call_output_text(install_call_id)
                .expect("install tool output")
        )?,
        json!({
            "completed": completed,
            "user_confirmed": true,
            "tool_type": "plugin",
            "action_type": "install",
            "tool_id": REMOTE_CALENDAR_PLUGIN_CONFIG_ID,
            "tool_name": "Calendar",
            "suggest_reason": suggest_reason
        })
    );
    assert_eq!(
        requests[1]
            .tool_by_name(CALENDAR_NAMESPACE, CALENDAR_CREATE_EVENT_TOOL)
            .is_some(),
        completed,
        "the resumed router should reflect the refreshed Apps tools"
    );
    drop(requests);
    let current_config = test.codex.config().await;
    let _ = test
        .codex
        .refresh_runtime_config(current_config, test.config.clone())
        .await;
    test.submit_turn("check whether Calendar is still installed")
        .await?;
    let requests = mock.requests();
    assert_eq!(requests.len(), 3);
    let recommendation_blocks = |index: usize| {
        requests[index]
            .message_input_texts("developer")
            .into_iter()
            .filter(|text| text.starts_with("<recommended_plugins>"))
            .collect::<Vec<_>>()
    };
    let initial = recommendation_blocks(0);
    assert_eq!(initial.len(), 1);
    assert_eq!(
        recommendation_blocks(2),
        initial,
        "refreshing recommendations must preserve the original block"
    );
    assert!(
        !tool_names(&requests[2].body_json())
            .iter()
            .any(|name| name == REQUEST_PLUGIN_INSTALL_TOOL_NAME),
        "the updated recommendations must stop offering to install Calendar"
    );
    assert_eq!(
        requests[2]
            .tool_by_name(CALENDAR_NAMESPACE, CALENDAR_CREATE_EVENT_TOOL)
            .is_some(),
        completed,
        "an unrelated runtime publication must retain the refreshed Apps catalog"
    );
    Ok(())
}

#[test_case(json!({"enabled": false, "plugins": []}); "legacy connectors")]
#[test_case(json!({
    "enabled": true,
    "plugins": [{"id": "plugin_github", "name": "github", "display_name": "GitHub"}]
}); "recommended plugins")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exec_omits_install_tools(recommendations: Value) -> Result<()> {
    skip_if_no_network!(Ok(()));

    let expect_list_tool = recommendations["enabled"] == json!(false);
    let server = start_mock_server().await;
    let apps_server = AppsTestServer::mount(&server).await?;
    mount_recommendations(
        &server,
        ResponseTemplate::new(200).set_body_json(recommendations),
    )
    .await;
    let mock = mount_sse_sequence(
        &server,
        vec![
            sse(vec![ev_response_created("resp-1"), ev_completed("resp-1")]),
            sse(vec![ev_response_created("resp-2"), ev_completed("resp-2")]),
        ],
    )
    .await;
    let test = build_test(&server, &apps_server).await?;
    test.submit_turn("list tools").await?;
    test.codex
        .set_app_server_client_info(
            Some("codex_exec".to_string()),
            /*app_server_client_version*/ None,
        )
        .await?;
    test.submit_turn("list tools").await?;

    let requests = mock.requests();
    let original_tools = tool_names(&requests[0].body_json());
    assert_eq!(
        original_tools
            .iter()
            .any(|name| name == LIST_AVAILABLE_PLUGINS_TO_INSTALL_TOOL_NAME),
        expect_list_tool
    );
    assert!(
        original_tools
            .iter()
            .any(|name| name == REQUEST_PLUGIN_INSTALL_TOOL_NAME)
    );
    let tools = tool_names(&requests[1].body_json());
    assert!(
        !tools
            .iter()
            .any(|name| name == LIST_AVAILABLE_PLUGINS_TO_INSTALL_TOOL_NAME)
    );
    assert!(
        !tools
            .iter()
            .any(|name| name == REQUEST_PLUGIN_INSTALL_TOOL_NAME)
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn endpoint_mode_with_no_eligible_candidates_exposes_no_suggestion_tools() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let apps_server = AppsTestServer::mount(&server).await?;
    mount_recommendations(
        &server,
        ResponseTemplate::new(200).set_body_json(json!({
            "enabled": true,
            "plugins": [{
                "id": "plugin_google_calendar",
                "name": "google-calendar",
                "display_name": "Google Calendar"
            }]
        })),
    )
    .await;
    let mock = mount_sse_once(
        &server,
        sse(vec![
            ev_response_created("resp-1"),
            ev_assistant_message("msg-1", "done"),
            ev_completed("resp-1"),
        ]),
    )
    .await;
    let mut builder = test_codex()
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_config({
            let apps_base_url = apps_server.chatgpt_base_url.clone();
            move |config| {
                configure_apps_without_search_tool(config, apps_base_url.as_str());
                config.tool_suggest.disabled_tools = vec![ToolSuggestDisabledTool::plugin(
                    "google-calendar@openai-curated-remote",
                )];
            }
        });
    let test = builder.build_with_auto_env(&server).await?;

    test.submit_turn("list tools").await?;

    let request = mock.single_request();
    assert!(
        !request
            .message_input_texts("developer")
            .join("\n")
            .contains("<recommended_plugins>")
    );
    let tools = tool_names(&request.body_json());
    assert!(
        !tools
            .iter()
            .any(|name| name == LIST_AVAILABLE_PLUGINS_TO_INSTALL_TOOL_NAME)
    );
    assert!(
        !tools
            .iter()
            .any(|name| name == REQUEST_PLUGIN_INSTALL_TOOL_NAME)
    );
    Ok(())
}
