use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::Result;
use app_test_support::ChatGptAuthFixture;
use app_test_support::MockResponsesConfig;
use app_test_support::TestAppServer;
use app_test_support::write_chatgpt_auth;
use axum::Json;
use axum::Router;
use axum::extract::State;
use axum::routing::get;
use codex_app_server_protocol::AppsInstalledParams;
use codex_app_server_protocol::AppsInstalledResponse;
use codex_app_server_protocol::AppsListParams;
use codex_app_server_protocol::AppsListResponse;
use codex_app_server_protocol::InstalledApp;
use codex_app_server_protocol::JSONRPCError;
use codex_app_server_protocol::RequestId;
use codex_app_server_protocol::ThreadStartParams;
use codex_app_server_protocol::ThreadStartResponse;
use codex_app_server_protocol::TurnStartParams;
use codex_app_server_protocol::TurnStatus;
use codex_app_server_protocol::UserInput;
use codex_config::types::AuthCredentialsStoreMode;
use codex_features::Feature;
use core_test_support::responses;
use pretty_assertions::assert_eq;
use rmcp::handler::server::ServerHandler;
use rmcp::model::CallToolRequestParams;
use rmcp::model::CallToolResult;
use rmcp::model::ContentBlock;
use rmcp::model::ListToolsResult;
use rmcp::model::ServerCapabilities;
use rmcp::model::ServerConfig;
use rmcp::model::Tool;
use rmcp::transport::StreamableHttpServerConfig;
use rmcp::transport::StreamableHttpService;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use serde_json::json;
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio::time::timeout;

use super::app_list::connector_tool;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);

#[tokio::test]
async fn installed_apps_force_refresh_only_refreshes_tools_snapshot() -> Result<()> {
    let fixture = InstalledAppsFixture::start().await?;
    let codex_home = configured_codex_home(fixture.base_url())?;
    let mut app_server = start_app_server(codex_home.path()).await?;

    let initially_empty = send_installed_request(&mut app_server, /*force_refresh*/ false).await?;
    assert_eq!(initially_empty, AppsInstalledResponse { apps: Vec::new() });
    assert_eq!(fixture.list_tools_calls(), 0);

    let refreshed = send_installed_request(&mut app_server, /*force_refresh*/ true).await?;
    assert_eq!(
        refreshed.apps,
        vec![
            InstalledApp {
                id: "alpha".to_string(),
                runtime_name: Some("Alpha Tool Name".to_string()),
                enabled: true,
                callable: true,
            },
            InstalledApp {
                id: "blocked".to_string(),
                runtime_name: Some("Policy Blocked Tool Name".to_string()),
                enabled: true,
                callable: false,
            },
            InstalledApp {
                id: "disabled".to_string(),
                runtime_name: Some("Locally Disabled Tool Name".to_string()),
                enabled: false,
                callable: false,
            },
        ]
    );
    assert_eq!(fixture.list_tools_calls(), 1);

    let cached = send_installed_request(&mut app_server, /*force_refresh*/ false).await?;
    assert_eq!(cached, refreshed);
    assert_eq!(fixture.list_tools_calls(), 1);

    fixture.set_tools(Vec::new());
    let empty = send_installed_request(&mut app_server, /*force_refresh*/ true).await?;
    assert_eq!(empty, AppsInstalledResponse { apps: Vec::new() });
    assert_eq!(fixture.list_tools_calls(), 2);

    let cached_empty = send_installed_request(&mut app_server, /*force_refresh*/ false).await?;
    assert_eq!(cached_empty, empty);
    assert_eq!(fixture.list_tools_calls(), 2);
    assert_eq!(fixture.directory_calls(), 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn installed_apps_threadless_refresh_updates_existing_thread_tools() -> Result<()> {
    let fixture = InstalledAppsFixture::start().await?;
    fixture.set_tools(vec![connector_tool("alpha", "Alpha")?]);
    let responses_server = responses::start_mock_server().await;
    let codex_home = configured_codex_home(fixture.base_url())?;
    write_chatgpt_auth(
        codex_home.path(),
        ChatGptAuthFixture::new("chatgpt-token")
            .account_id("account-123")
            .chatgpt_user_id("user-123")
            .chatgpt_account_id("account-123")
            .plan_type("sci_plus"),
        AuthCredentialsStoreMode::File,
    )?;
    MockResponsesConfig::new(&responses_server.uri())
        .with_root_config(&format!(
            "chatgpt_base_url = {:?}\nmcp_oauth_credentials_store = \"file\"",
            fixture.base_url(),
        ))
        .enable_feature(Feature::Apps)
        .disable_feature(Feature::CodeMode)
        .disable_feature(Feature::CodeModeOnly)
        .disable_feature(Feature::ToolSearch)
        .write(codex_home.path())?;
    let mut app_server = start_app_server(codex_home.path()).await?;
    let ThreadStartResponse { thread, .. } = app_server
        .start_thread(ThreadStartParams::default())
        .await?;

    for (index, (connector_id, connector_name)) in [("alpha", "Alpha"), ("beta", "Beta")]
        .into_iter()
        .enumerate()
    {
        if index > 0 {
            fixture.set_tools(vec![connector_tool(connector_id, connector_name)?]);
            send_installed_request(&mut app_server, /*force_refresh*/ true).await?;
        }
        let response_id = format!("response-{connector_id}");
        let response = responses::mount_sse_once(
            &responses_server,
            responses::sse(vec![
                responses::ev_response_created(&response_id),
                responses::ev_assistant_message("message", "done"),
                responses::ev_completed(&response_id),
            ]),
        )
        .await;
        app_server
            .start_turn_and_wait_for_completion(TurnStartParams {
                thread_id: thread.id.clone(),
                input: vec![UserInput::Text {
                    text: "Show the available apps".to_string(),
                    text_elements: Vec::new(),
                }],
                ..Default::default()
            })
            .await?;

        let body = response.single_request().body_json();
        for candidate in ["alpha", "beta"] {
            assert_eq!(
                responses::namespace_child_tool(
                    &body,
                    &format!("mcp__codex_apps__{candidate}"),
                    &format!("connector_{candidate}"),
                )
                .is_some(),
                candidate == connector_id,
                "the existing thread should expose the refreshed Apps catalog: {body}",
            );
        }
        assert_eq!(fixture.list_tools_calls(), index + 1);
    }
    let request_id = app_server
        .send_apps_list_request(AppsListParams {
            limit: None,
            cursor: None,
            thread_id: None,
            force_refetch: true,
        })
        .await?;
    let _: AppsListResponse =
        timeout(DEFAULT_TIMEOUT, app_server.read_response(request_id)).await??;
    assert_eq!(fixture.directory_calls(), 2);
    Ok(())
}

#[tokio::test]
async fn installed_apps_global_disable_retains_tool_derived_identities() -> Result<()> {
    let fixture = InstalledAppsFixture::start().await?;
    let codex_home = configured_codex_home(fixture.base_url())?;
    let committed = {
        let mut app_server = start_app_server(codex_home.path()).await?;
        send_installed_request(&mut app_server, /*force_refresh*/ true).await?
    };
    let mut expected_disabled = committed;
    for app in &mut expected_disabled.apps {
        app.enabled = false;
        app.callable = false;
    }

    let config_path = codex_home.path().join("config.toml");
    let config = std::fs::read_to_string(&config_path)?;
    std::fs::write(&config_path, config.replace("apps = true", "apps = false"))?;
    let mut app_server = start_app_server(codex_home.path()).await?;

    let cached = send_installed_request(&mut app_server, /*force_refresh*/ false).await?;
    assert_eq!(cached, expected_disabled);
    let force_refresh = send_installed_request(&mut app_server, /*force_refresh*/ true).await?;
    assert_eq!(force_refresh, cached);
    assert_eq!(fixture.list_tools_calls(), 1);

    Ok(())
}

#[tokio::test]
async fn installed_apps_thread_id_uses_effective_thread_config() -> Result<()> {
    let fixture = InstalledAppsFixture::start().await?;
    let codex_home = configured_codex_home(fixture.base_url())?;
    let mut app_server = start_app_server(codex_home.path()).await?;
    let mut expected = send_installed_request(&mut app_server, /*force_refresh*/ true).await?;

    let request_id = app_server
        .send_thread_start_request_with_auto_env(ThreadStartParams {
            config: Some(HashMap::from([(
                "apps.alpha.enabled".to_string(),
                json!(false),
            )])),
            ..Default::default()
        })
        .await?;
    let ThreadStartResponse { thread, .. } =
        timeout(DEFAULT_TIMEOUT, app_server.read_response(request_id)).await??;

    let alpha = expected
        .apps
        .iter_mut()
        .find(|app| app.id == "alpha")
        .expect("alpha app should be installed");
    alpha.enabled = false;
    alpha.callable = false;

    for force_refresh in [false, true] {
        let request_id = app_server
            .send_apps_installed_request(AppsInstalledParams {
                thread_id: Some(thread.id.clone()),
                force_refresh,
            })
            .await?;
        let response: AppsInstalledResponse =
            timeout(DEFAULT_TIMEOUT, app_server.read_response(request_id)).await??;
        assert_eq!(response, expected);
    }

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn installed_apps_thread_refresh_updates_live_tools_and_retains_them_on_failure() -> Result<()>
{
    let fixture = InstalledAppsFixture::start().await?;
    fixture.set_tools(vec![connector_tool("alpha", "Alpha")?]);
    let responses_server = responses::start_mock_server().await;
    let codex_home = configured_codex_home(fixture.base_url())?;
    MockResponsesConfig::new(&responses_server.uri())
        .with_root_config(&format!(
            "chatgpt_base_url = {:?}\nmcp_oauth_credentials_store = \"file\"",
            fixture.base_url()
        ))
        .enable_feature(Feature::Apps)
        .write(codex_home.path())?;
    let mut app_server = start_app_server(codex_home.path()).await?;
    let ThreadStartResponse { thread, .. } = app_server
        .start_thread(ThreadStartParams::default())
        .await?;

    let initial_model_request = responses::mount_sse_once(
        &responses_server,
        responses::sse(vec![responses::ev_completed("before-refresh")]),
    )
    .await;
    let completed = timeout(
        DEFAULT_TIMEOUT,
        app_server.start_turn_and_wait_for_completion(TurnStartParams {
            thread_id: thread.id.clone(),
            input: vec![UserInput::Text {
                text: "Which tools are available?".to_string(),
                text_elements: Vec::new(),
            }],
            ..Default::default()
        }),
    )
    .await??;
    assert_eq!(completed.turn.status, TurnStatus::Completed);
    assert!(
        initial_model_request
            .single_request()
            .tool_by_name("mcp__codex_apps__alpha", "connector_alpha")
            .is_some()
    );

    fixture.set_tools(vec![connector_tool("beta", "Beta")?]);
    let expected = AppsInstalledResponse {
        apps: vec![InstalledApp {
            id: "beta".to_string(),
            runtime_name: Some("Beta".to_string()),
            enabled: true,
            callable: true,
        }],
    };

    for (call_id, refresh_fails) in [("after-refresh", false), ("after-failed-refresh", true)] {
        if refresh_fails {
            fixture.fail_next_list_tools();
        }
        let list_tools_calls = fixture.list_tools_calls();
        let mut request_id = app_server
            .send_apps_installed_request(AppsInstalledParams {
                thread_id: Some(thread.id.clone()),
                force_refresh: true,
            })
            .await?;
        if refresh_fails {
            let error = timeout(
                DEFAULT_TIMEOUT,
                app_server.read_stream_until_error_message(RequestId::Integer(request_id)),
            )
            .await??;
            assert_eq!(error.error.code, -32603);
            request_id = app_server
                .send_apps_installed_request(AppsInstalledParams {
                    thread_id: Some(thread.id.clone()),
                    force_refresh: false,
                })
                .await?;
        }
        let installed: AppsInstalledResponse =
            timeout(DEFAULT_TIMEOUT, app_server.read_response(request_id)).await??;
        assert_eq!(installed, expected);
        assert_eq!(fixture.list_tools_calls(), list_tools_calls + 1);

        let model_requests = responses::mount_sse_sequence(
            &responses_server,
            vec![
                responses::sse(vec![
                    responses::ev_function_call_with_namespace(
                        call_id,
                        "mcp__codex_apps__beta",
                        "connector_beta",
                        "{}",
                    ),
                    responses::ev_completed(call_id),
                ]),
                responses::sse(vec![responses::ev_completed("done")]),
            ],
        )
        .await;
        let completed = timeout(
            DEFAULT_TIMEOUT,
            app_server.start_turn_and_wait_for_completion(TurnStartParams {
                thread_id: thread.id.clone(),
                input: vec![UserInput::Text {
                    text: "Call Beta.".to_string(),
                    text_elements: Vec::new(),
                }],
                ..Default::default()
            }),
        )
        .await??;
        assert_eq!(completed.turn.status, TurnStatus::Completed);
        let requests = model_requests.requests();
        assert_eq!(requests.len(), 2);
        assert!(
            requests[0]
                .tool_by_name("mcp__codex_apps__beta", "connector_beta")
                .is_some()
        );
        assert!(
            requests[0]
                .tool_by_name("mcp__codex_apps__alpha", "connector_alpha")
                .is_none()
        );
        assert_eq!(
            requests[1].function_call_output(call_id)["output"][1],
            json!({"type": "input_text", "text": "called connector_beta"})
        );
        assert_eq!(fixture.list_tools_calls(), list_tools_calls + 1);
    }
    Ok(())
}

#[tokio::test]
async fn installed_apps_failed_force_refresh_retains_previous_snapshot() -> Result<()> {
    let fixture = InstalledAppsFixture::start().await?;
    let codex_home = configured_codex_home(fixture.base_url())?;
    let mut app_server = start_app_server(codex_home.path()).await?;

    let committed = send_installed_request(&mut app_server, /*force_refresh*/ true).await?;
    // A stray reconnect would publish an empty catalog over the committed one.
    assert!(!committed.apps.is_empty());
    fixture.set_tools(Vec::new());
    fixture.fail_next_list_tools();
    let request_id = app_server
        .send_apps_installed_request(AppsInstalledParams {
            thread_id: None,
            force_refresh: true,
        })
        .await?;
    let error: JSONRPCError = timeout(
        DEFAULT_TIMEOUT,
        app_server.read_stream_until_error_message(RequestId::Integer(request_id)),
    )
    .await??;
    assert_eq!(error.error.code, -32603);

    let retained = send_installed_request(&mut app_server, /*force_refresh*/ false).await?;
    assert_eq!(retained, committed);
    assert_eq!(fixture.list_tools_calls(), 2);
    Ok(())
}

async fn start_app_server(codex_home: &Path) -> Result<TestAppServer> {
    TestAppServer::builder()
        .with_codex_home(codex_home)
        .without_managed_config()
        .build_initialized_with_timeout(DEFAULT_TIMEOUT)
        .await
}

async fn send_installed_request(
    app_server: &mut TestAppServer,
    force_refresh: bool,
) -> Result<AppsInstalledResponse> {
    let request_id = app_server
        .send_apps_installed_request(AppsInstalledParams {
            thread_id: None,
            force_refresh,
        })
        .await?;
    timeout(DEFAULT_TIMEOUT, app_server.read_response(request_id)).await?
}

fn configured_codex_home(base_url: &str) -> Result<TempDir> {
    let codex_home = TempDir::new()?;
    std::fs::write(
        codex_home.path().join("config.toml"),
        format!(
            r#"
chatgpt_base_url = "{base_url}"
mcp_oauth_credentials_store = "file"

[features]
apps = true

[apps.blocked]
default_tools_enabled = false

[apps.disabled]
enabled = false
"#,
        ),
    )?;
    write_chatgpt_auth(
        codex_home.path(),
        ChatGptAuthFixture::new("chatgpt-token")
            .account_id("account-123")
            .chatgpt_user_id("user-123")
            .chatgpt_account_id("account-123")
            .plan_type("team"),
        AuthCredentialsStoreMode::File,
    )?;
    Ok(codex_home)
}

#[derive(Clone)]
struct InstalledAppsMcpServer {
    state: Arc<InstalledAppsServerState>,
}

impl ServerHandler for InstalledAppsMcpServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: rmcp::service::RequestContext<rmcp::service::RoleServer>,
    ) -> Result<rmcp::model::CallToolResponse, rmcp::ErrorData> {
        Ok(
            CallToolResult::success(vec![ContentBlock::text(format!("called {}", request.name))])
                .into(),
        )
    }

    fn list_tools(
        &self,
        _request: Option<rmcp::model::PaginatedRequestParams>,
        _context: rmcp::service::RequestContext<rmcp::service::RoleServer>,
    ) -> impl std::future::Future<Output = Result<ListToolsResult, rmcp::ErrorData>> + Send + '_
    {
        let state = Arc::clone(&self.state);
        async move {
            state.list_tools_calls.fetch_add(1, Ordering::SeqCst);
            let should_fail = state.fail_next.swap(false, Ordering::SeqCst);
            if should_fail {
                return Err(rmcp::ErrorData::internal_error(
                    "injected tools/list failure",
                    None,
                ));
            }

            Ok(ListToolsResult::with_all_items(
                state
                    .tools
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone(),
            ))
        }
    }
}

struct InstalledAppsServerState {
    tools: Mutex<Vec<Tool>>,
    list_tools_calls: AtomicUsize,
    directory_calls: AtomicUsize,
    fail_next: AtomicBool,
}

struct InstalledAppsFixture {
    base_url: String,
    state: Arc<InstalledAppsServerState>,
    handle: JoinHandle<()>,
}

impl InstalledAppsFixture {
    async fn start() -> Result<Self> {
        let mut synthetic_link = connector_tool("link-only", "Link Only")?;
        synthetic_link
            .meta
            .as_mut()
            .expect("connector tool should have metadata")
            .0
            .insert("_codex_apps".to_string(), json!({ "synthetic_link": true }));
        let state = Arc::new(InstalledAppsServerState {
            tools: Mutex::new(vec![
                connector_tool("alpha", "Alpha Tool Name")?,
                connector_tool("blocked", "Policy Blocked Tool Name")?,
                connector_tool("disabled", "Locally Disabled Tool Name")?,
                connector_tool("alpha", "Duplicate Alpha Tool Name")?,
                connector_tool("", "Empty Connector ID")?,
                Tool::new(
                    "missing_connector_id",
                    "Missing connector id",
                    Arc::new(Default::default()),
                ),
                synthetic_link,
            ]),
            list_tools_calls: AtomicUsize::new(0),
            directory_calls: AtomicUsize::new(0),
            fail_next: AtomicBool::new(false),
        });
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let mcp_service = StreamableHttpService::new(
            {
                let state = Arc::clone(&state);
                move || {
                    Ok(InstalledAppsMcpServer {
                        state: Arc::clone(&state),
                    })
                }
            },
            Arc::new(LocalSessionManager::default()),
            StreamableHttpServerConfig::default(),
        );
        let router = Router::new()
            .route(
                "/api/codex/config/bundle",
                get(|| async { Json(json!({})) }),
            )
            .route("/connectors/directory/list", get(list_directory_apps))
            .route(
                "/connectors/directory/list_workspace",
                get(list_directory_apps),
            )
            .nest_service("/api/codex/ps/mcp", mcp_service)
            .with_state(Arc::clone(&state));
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        Ok(Self {
            base_url: format!("http://{address}"),
            state,
            handle,
        })
    }

    fn base_url(&self) -> &str {
        &self.base_url
    }

    fn list_tools_calls(&self) -> usize {
        self.state.list_tools_calls.load(Ordering::SeqCst)
    }

    fn set_tools(&self, tools: Vec<Tool>) {
        *self
            .state
            .tools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = tools;
    }

    fn directory_calls(&self) -> usize {
        self.state.directory_calls.load(Ordering::SeqCst)
    }

    fn fail_next_list_tools(&self) {
        self.state.fail_next.store(true, Ordering::SeqCst);
    }
}

impl Drop for InstalledAppsFixture {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn list_directory_apps(
    State(state): State<Arc<InstalledAppsServerState>>,
) -> Json<serde_json::Value> {
    state.directory_calls.fetch_add(1, Ordering::SeqCst);
    Json(json!({ "apps": [], "next_token": null }))
}
