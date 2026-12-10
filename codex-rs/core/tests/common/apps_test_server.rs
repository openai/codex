use crate::PathExt;
use crate::test_codex::TestCodexBuilder;
use crate::test_codex::test_codex;
use anyhow::Result;
use codex_config::types::AppToolApproval;
use codex_core::config::Config;
use codex_extension_api::ExtensionFuture;
use codex_extension_api::McpServerContribution;
use codex_extension_api::McpServerContributionContext;
use codex_extension_api::McpServerContributor;
use codex_features::Feature;
use codex_login::CodexAuth;
use codex_models_manager::bundled_models_response;
use codex_protocol::config_types::ApprovalsReviewer;
use serde_json::Value;
use serde_json::json;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::Request;
use wiremock::Respond;
use wiremock::ResponseTemplate;
use wiremock::matchers::method;
use wiremock::matchers::path;
use wiremock::matchers::path_regex;

const CONNECTOR_ID: &str = "calendar";
pub const LINK_ID: &str = "link_calendar";
const CONNECTOR_NAME: &str = "Calendar";
const DISCOVERABLE_CALENDAR_ID: &str = "connector_2128aebfecb84f64a069897515042a44";
const DISCOVERABLE_GMAIL_ID: &str = "connector_68df038e0ba48191908c8434991bbac2";
const CONNECTOR_DESCRIPTION: &str = "Plan events and manage your calendar.";
const CODEX_APPS_META_KEY: &str = "_codex_apps";
const CODEX_APPS_MCP_PATH_REGEX: &str = "^/(?:api/codex|backend-api)/ps/mcp/?$";
const HOSTED_PLUGIN_RUNTIME_MCP_PATH_REGEX: &str = "^/(?:api/codex|backend-api)/ps/mcp/?$";
const PROTOCOL_VERSION: &str = "2025-11-25";
const SERVER_NAME: &str = "codex-apps-test";
const SERVER_VERSION: &str = "1.0.0";
const SEARCHABLE_TOOL_COUNT: usize = 100;
const CALENDAR_CREATE_EVENT_TOOL_NAME: &str = "calendar_create_event";
const CALENDAR_APP_ONLY_TOOL_NAME: &str = "calendar_app_only_action";
pub const CALENDAR_EXTRACT_TEXT_TOOL_NAME: &str = "calendar_extract_text";
const CALENDAR_LIST_EVENTS_TOOL_NAME: &str = "calendar_list_events";
pub const DIRECT_CALENDAR_CREATE_EVENT_TOOL: &str = "mcp__codex_apps__calendar__create_event";
pub const DIRECT_CALENDAR_APP_ONLY_TOOL: &str = "mcp__codex_apps__calendar__app_only_action";
pub const DIRECT_CALENDAR_LIST_EVENTS_TOOL: &str = "mcp__codex_apps__calendar__list_events";
pub const DIRECT_CALENDAR_EXTRACT_TEXT_TOOL: &str = "mcp__codex_apps__calendar__extract_text";
pub const SEARCH_CALENDAR_NAMESPACE: &str = "mcp__codex_apps__calendar";
pub const SEARCH_CALENDAR_APP_ONLY_TOOL: &str = "_app_only_action";
pub const SEARCH_CALENDAR_CREATE_TOOL: &str = "_create_event";
pub const SEARCH_CALENDAR_EXTRACT_TEXT_TOOL: &str = "_extract_text";
pub const SEARCH_CALENDAR_LIST_TOOL: &str = "_list_events";
pub const CALENDAR_CREATE_EVENT_RESOURCE_URI: &str =
    "connector://calendar/tools/calendar_create_event";
pub const CALENDAR_CREATE_EVENT_MCP_APP_RESOURCE_URI: &str =
    "ui://widget/calendar-create-event.html";
const CALENDAR_LIST_EVENTS_RESOURCE_URI: &str = "connector://calendar/tools/calendar_list_events";
pub const DOCUMENT_EXTRACT_TEXT_RESOURCE_URI: &str =
    "connector://calendar/tools/calendar_extract_text";

type AppsStartupInitializeGate =
    Arc<Mutex<VecDeque<(mpsc::Receiver<()>, Option<ResponseTemplate>)>>>;

pub struct HostedMessagingServer(pub String);

impl McpServerContributor<Config> for HostedMessagingServer {
    fn id(&self) -> &'static str {
        "hosted_user_messaging_fixture"
    }

    fn contribute<'a>(
        &'a self,
        _context: McpServerContributionContext<'a, Config>,
    ) -> ExtensionFuture<'a, Vec<McpServerContribution>> {
        Box::pin(async move {
            vec![McpServerContribution::HostedApps {
                config: Box::new(
                    serde_json::from_value(json!({
                        "url": self.0,
                        "default_tools_approval_mode": "approve",
                        "supports_parallel_tool_calls": true
                    }))
                    .expect("host-owned messaging MCP config"),
                ),
                protocol_mode: None,
                request_hook: None,
                auth_provider: None,
            }]
        })
    }
}

#[derive(Clone)]
pub struct AppsTestServer {
    pub chatgpt_base_url: String,
}

#[derive(Clone)]
pub struct AppsTestServerStartupControl {
    initialize_attempts: Arc<AtomicUsize>,
    remaining_initialize_failures: Arc<AtomicUsize>,
    successful_initialize_gate: AppsStartupInitializeGate,
}

impl AppsTestServerStartupControl {
    pub fn fail_next_initialize_attempts(&self, attempts: usize) {
        self.remaining_initialize_failures
            .store(attempts, Ordering::SeqCst);
    }

    pub fn initialize_attempts(&self) -> usize {
        self.initialize_attempts.load(Ordering::SeqCst)
    }

    /// Holds one successful startup without turning recovery into a fresh runtime refresh.
    /// Multiple holds are consumed in order, so tests can gate startup and recovery in advance.
    pub fn hold_next_successful_initialize(&self) -> mpsc::Sender<()> {
        self.hold_initialize(/*response_override*/ None)
    }

    /// Hold the next successful handshake and return a non-retryable HTTP error on release.
    pub fn hold_initialize_until_failure(&self) -> mpsc::Sender<()> {
        self.hold_initialize(Some(ResponseTemplate::new(400)))
    }

    fn hold_initialize(&self, response_override: Option<ResponseTemplate>) -> mpsc::Sender<()> {
        let (release, gate) = mpsc::channel();
        self.successful_initialize_gate
            .lock()
            .expect("Apps initialization gate lock should not be poisoned")
            .push_back((gate, response_override));
        release
    }
}

#[derive(Clone, Copy)]
pub enum AppsTestToolLoading {
    Direct,
    Searchable,
}

#[derive(Clone)]
enum AppsTestToolsListBehavior {
    AlwaysAvailable,
    AvailableWhen(Arc<AtomicBool>),
    AlwaysUnavailable,
    Custom(Arc<Mutex<Vec<Value>>>),
    SearchableToolSchema { name: String, input_schema: Value },
}

impl AppsTestServer {
    pub async fn mount(server: &MockServer) -> Result<Self> {
        Self::mount_with_connector_name(server, CONNECTOR_NAME).await
    }

    pub async fn mount_searchable(server: &MockServer) -> Result<Self> {
        Self::mount_searchable_tools(server, AppsTestToolsListBehavior::AlwaysAvailable).await
    }

    pub async fn mount_searchable_with_tool_schema(
        server: &MockServer,
        name: &str,
        input_schema: Value,
    ) -> Result<Self> {
        Self::mount_searchable_tools(
            server,
            AppsTestToolsListBehavior::SearchableToolSchema {
                name: name.to_string(),
                input_schema,
            },
        )
        .await
    }

    async fn mount_searchable_tools(
        server: &MockServer,
        tools_list_behavior: AppsTestToolsListBehavior,
    ) -> Result<Self> {
        mount_oauth_metadata(server).await;
        mount_connectors_directory(server).await;
        mount_streamable_http_json_rpc(
            server,
            CONNECTOR_NAME.to_string(),
            CONNECTOR_DESCRIPTION.to_string(),
            /*searchable*/ true,
            /*include_app_only_tool*/ false,
            tools_list_behavior,
        )
        .await;
        Ok(Self {
            chatgpt_base_url: server.uri(),
        })
    }

    pub async fn mount_hosted_plugin_runtime_searchable(server: &MockServer) -> Result<Self> {
        mount_oauth_metadata(server).await;
        mount_connectors_directory(server).await;
        mount_streamable_http_json_rpc_at_path(
            server,
            HOSTED_PLUGIN_RUNTIME_MCP_PATH_REGEX,
            CONNECTOR_NAME.to_string(),
            CONNECTOR_DESCRIPTION.to_string(),
            /*searchable*/ true,
            /*include_app_only_tool*/ false,
            AppsTestToolsListBehavior::AlwaysAvailable,
        )
        .await;
        Ok(Self {
            chatgpt_base_url: server.uri(),
        })
    }

    pub async fn mount_with_connector_name(
        server: &MockServer,
        connector_name: &str,
    ) -> Result<Self> {
        mount_oauth_metadata(server).await;
        mount_connectors_directory(server).await;
        mount_streamable_http_json_rpc(
            server,
            connector_name.to_string(),
            CONNECTOR_DESCRIPTION.to_string(),
            /*searchable*/ false,
            /*include_app_only_tool*/ false,
            AppsTestToolsListBehavior::AlwaysAvailable,
        )
        .await;
        Ok(Self {
            chatgpt_base_url: server.uri(),
        })
    }

    pub async fn mount_with_app_only_tool(
        server: &MockServer,
        tool_loading: AppsTestToolLoading,
    ) -> Result<Self> {
        mount_oauth_metadata(server).await;
        mount_connectors_directory(server).await;
        mount_streamable_http_json_rpc(
            server,
            CONNECTOR_NAME.to_string(),
            CONNECTOR_DESCRIPTION.to_string(),
            matches!(tool_loading, AppsTestToolLoading::Searchable),
            /*include_app_only_tool*/ true,
            AppsTestToolsListBehavior::AlwaysAvailable,
        )
        .await;
        Ok(Self {
            chatgpt_base_url: server.uri(),
        })
    }

    pub async fn mount_with_startup_control(
        server: &MockServer,
    ) -> Result<(Self, AppsTestServerStartupControl)> {
        mount_oauth_metadata(server).await;
        mount_connectors_directory(server).await;
        let control = AppsTestServerStartupControl {
            initialize_attempts: Arc::new(AtomicUsize::new(0)),
            remaining_initialize_failures: Arc::new(AtomicUsize::new(0)),
            successful_initialize_gate: Arc::new(Mutex::new(VecDeque::new())),
        };
        mount_streamable_http_json_rpc_with_startup_control(
            server,
            CODEX_APPS_MCP_PATH_REGEX,
            CONNECTOR_NAME.to_string(),
            CONNECTOR_DESCRIPTION.to_string(),
            /*searchable*/ true,
            /*include_app_only_tool*/ false,
            AppsTestToolsListBehavior::AlwaysAvailable,
            Some(Arc::clone(&control.initialize_attempts)),
            Some(Arc::clone(&control.remaining_initialize_failures)),
            Some(Arc::clone(&control.successful_initialize_gate)),
        )
        .await;
        Ok((
            Self {
                chatgpt_base_url: server.uri(),
            },
            control,
        ))
    }

    pub async fn mount_with_tools_available_when(
        server: &MockServer,
        tools_available: Arc<AtomicBool>,
    ) -> Result<Self> {
        Self::mount_with_tools_list_behavior(
            server,
            AppsTestToolsListBehavior::AvailableWhen(tools_available),
        )
        .await
    }

    pub async fn mount_with_tools(
        server: &MockServer,
        tools: Arc<Mutex<Vec<Value>>>,
    ) -> Result<Self> {
        Self::mount_with_tools_list_behavior(server, AppsTestToolsListBehavior::Custom(tools)).await
    }

    pub async fn mount_search_mcp(server: &MockServer, routed_action: &str) -> Result<Self> {
        let tool = Self::search_mcp_tool(routed_action);
        Self::mount_with_tools(server, Arc::new(Mutex::new(vec![tool]))).await
    }

    pub fn search_mcp_tool(routed_action: &str) -> Value {
        let connector = "connector_openai_search_service";
        json!({
            "name": "search_service.web_run",
            "title": "web_run",
            "description": "Search",
            "inputSchema": {"type": "object"},
            "annotations": {"readOnlyHint": true, "destructiveHint": false, "openWorldHint": true},
            "_meta": {
                "connector_id": connector,
                "connector_name": "Search",
                "_codex_apps": {
                    "resource_uri": format!("/{connector}/link_search_service/{routed_action}"),
                    "contains_mcp_source": true,
                    "connector_id": connector,
                },
            },
        })
    }

    pub async fn mount_without_tools(server: &MockServer) -> Result<Self> {
        Self::mount_with_tools_list_behavior(server, AppsTestToolsListBehavior::AlwaysUnavailable)
            .await
    }

    async fn mount_with_tools_list_behavior(
        server: &MockServer,
        tools_list_behavior: AppsTestToolsListBehavior,
    ) -> Result<Self> {
        mount_oauth_metadata(server).await;
        mount_connectors_directory(server).await;
        mount_streamable_http_json_rpc(
            server,
            CONNECTOR_NAME.to_string(),
            CONNECTOR_DESCRIPTION.to_string(),
            /*searchable*/ false,
            /*include_app_only_tool*/ false,
            tools_list_behavior,
        )
        .await;
        Ok(Self {
            chatgpt_base_url: server.uri(),
        })
    }
}

pub fn configure_search_capable_model(config: &mut Config) {
    let mut model_catalog = bundled_models_response().expect("bundled models.json should parse");
    let model = model_catalog
        .models
        .iter_mut()
        .find(|model| model.slug == "gpt-5.5")
        .expect("gpt-5.5 exists in bundled models.json");
    config.model = Some("gpt-5.5".to_string());
    model.supports_search_tool = true;
    config.model_catalog = Some(model_catalog);
}

fn configure_apps(config: &mut Config, apps_base_url: &str) {
    config
        .features
        .enable(Feature::Apps)
        .expect("test config should allow feature update");
    config.chatgpt_base_url = apps_base_url.to_string();
}

pub fn configure_search_capable_apps(config: &mut Config, apps_base_url: &str) {
    configure_apps(config, apps_base_url);
    configure_search_capable_model(config);
}

pub fn apps_enabled_builder(apps_base_url: impl Into<String>) -> TestCodexBuilder {
    let apps_base_url = apps_base_url.into();
    test_codex()
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_config(move |config| configure_apps(config, apps_base_url.as_str()))
}

pub fn set_default_app_approval_mode_and_reviewer(
    config: &mut Config,
    approval_mode: AppToolApproval,
    reviewer: ApprovalsReviewer,
) {
    let path = config.codex_home.join("config.toml").abs();
    let user_config = serde_json::from_value(json!({
        "apps": { "_default": {
            "approvals_reviewer": reviewer,
            "default_tools_approval_mode": approval_mode,
        } }
    }))
    .expect("apps config should parse");
    config.config_layer_stack = config
        .config_layer_stack
        .with_user_config(&path, user_config)
        .expect("apps user config should be valid");
}

pub fn search_capable_apps_builder(apps_base_url: impl Into<String>) -> TestCodexBuilder {
    let apps_base_url = apps_base_url.into();
    test_codex()
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_config(move |config| configure_search_capable_apps(config, apps_base_url.as_str()))
}

fn apps_tool_call_id(body: &Value) -> Option<&str> {
    body.get("params")?
        .get("_meta")?
        .get(CODEX_APPS_META_KEY)?
        .get("call_id")?
        .as_str()
}

pub async fn recorded_apps_tool_calls(server: &MockServer) -> Vec<Value> {
    server
        .received_requests()
        .await
        .expect("mock server should capture requests")
        .into_iter()
        .filter_map(|request| {
            let body: Value = serde_json::from_slice(&request.body).ok()?;
            (matches!(
                request.url.path(),
                "/api/codex/ps/mcp" | "/backend-api/ps/mcp"
            ) && body.get("method").and_then(Value::as_str) == Some("tools/call"))
            .then_some(body)
        })
        .collect()
}

pub async fn recorded_apps_tool_call_by_call_id(server: &MockServer, call_id: &str) -> Value {
    let matches = recorded_apps_tool_calls(server)
        .await
        .into_iter()
        .filter(|body| apps_tool_call_id(body) == Some(call_id))
        .collect::<Vec<_>>();
    assert_eq!(
        matches.len(),
        1,
        "expected exactly one apps tools/call request for call_id {call_id}"
    );
    matches
        .into_iter()
        .next()
        .expect("matching apps tools/call request should be recorded")
}

pub async fn recorded_apps_tool_call_by_name(server: &MockServer, tool_name: &str) -> Value {
    let matches = recorded_apps_tool_calls(server)
        .await
        .into_iter()
        .filter(|body| body.pointer("/params/name").and_then(Value::as_str) == Some(tool_name))
        .collect::<Vec<_>>();
    assert_eq!(
        matches.len(),
        1,
        "expected exactly one apps tools/call request for tool {tool_name}"
    );
    matches
        .into_iter()
        .next()
        .expect("matching apps tools/call request should be recorded")
}

async fn mount_oauth_metadata(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/.well-known/oauth-authorization-server/mcp"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "authorization_endpoint": format!("{}/oauth/authorize", server.uri()),
            "token_endpoint": format!("{}/oauth/token", server.uri()),
            "scopes_supported": [""],
        })))
        .mount(server)
        .await;
}

async fn mount_connectors_directory(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/connectors/directory/list"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "apps": [
                {
                    "id": DISCOVERABLE_CALENDAR_ID,
                    "name": "Google Calendar",
                    "description": "Plan events and schedules.",
                },
                {
                    "id": DISCOVERABLE_GMAIL_ID,
                    "name": "Gmail",
                    "description": "Find and summarize email threads.",
                }
            ],
            "nextToken": null
        })))
        .mount(server)
        .await;

    Mock::given(method("GET"))
        .and(path("/connectors/directory/list_workspace"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "apps": [],
            "nextToken": null
        })))
        .mount(server)
        .await;
}

async fn mount_streamable_http_json_rpc(
    server: &MockServer,
    connector_name: String,
    connector_description: String,
    searchable: bool,
    include_app_only_tool: bool,
    tools_list_behavior: AppsTestToolsListBehavior,
) {
    mount_streamable_http_json_rpc_at_path(
        server,
        CODEX_APPS_MCP_PATH_REGEX,
        connector_name,
        connector_description,
        searchable,
        include_app_only_tool,
        tools_list_behavior,
    )
    .await;
}

async fn mount_streamable_http_json_rpc_at_path(
    server: &MockServer,
    mcp_path_regex: &str,
    connector_name: String,
    connector_description: String,
    searchable: bool,
    include_app_only_tool: bool,
    tools_list_behavior: AppsTestToolsListBehavior,
) {
    mount_streamable_http_json_rpc_with_startup_control(
        server,
        mcp_path_regex,
        connector_name,
        connector_description,
        searchable,
        include_app_only_tool,
        tools_list_behavior,
        /*initialize_attempts*/ None,
        /*remaining_initialize_failures*/ None,
        /*successful_initialize_gate*/ None,
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
async fn mount_streamable_http_json_rpc_with_startup_control(
    server: &MockServer,
    mcp_path_regex: &str,
    connector_name: String,
    connector_description: String,
    searchable: bool,
    include_app_only_tool: bool,
    tools_list_behavior: AppsTestToolsListBehavior,
    initialize_attempts: Option<Arc<AtomicUsize>>,
    remaining_initialize_failures: Option<Arc<AtomicUsize>>,
    successful_initialize_gate: Option<AppsStartupInitializeGate>,
) {
    Mock::given(method("POST"))
        .and(path_regex(mcp_path_regex))
        .respond_with(CodexAppsJsonRpcResponder {
            connector_name,
            connector_description,
            searchable,
            include_app_only_tool,
            tools_list_behavior,
            initialize_attempts,
            remaining_initialize_failures,
            successful_initialize_gate,
        })
        .mount(server)
        .await;
}

struct CodexAppsJsonRpcResponder {
    connector_name: String,
    connector_description: String,
    searchable: bool,
    include_app_only_tool: bool,
    tools_list_behavior: AppsTestToolsListBehavior,
    initialize_attempts: Option<Arc<AtomicUsize>>,
    remaining_initialize_failures: Option<Arc<AtomicUsize>>,
    successful_initialize_gate: Option<AppsStartupInitializeGate>,
}

impl Respond for CodexAppsJsonRpcResponder {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let body: Value = match serde_json::from_slice(&request.body) {
            Ok(body) => body,
            Err(error) => {
                return ResponseTemplate::new(400).set_body_json(json!({
                    "error": format!("invalid JSON-RPC body: {error}"),
                }));
            }
        };

        let Some(method) = body.get("method").and_then(Value::as_str) else {
            return ResponseTemplate::new(400).set_body_json(json!({
                "error": "missing method in JSON-RPC request",
            }));
        };

        match method {
            "initialize" => {
                if let Some(initialize_attempts) = &self.initialize_attempts {
                    initialize_attempts.fetch_add(1, Ordering::SeqCst);
                }
                if self
                    .remaining_initialize_failures
                    .as_ref()
                    .is_some_and(|remaining| {
                        remaining
                            .try_update(Ordering::SeqCst, Ordering::SeqCst, |remaining| {
                                remaining.checked_sub(1)
                            })
                            .is_ok()
                    })
                {
                    return ResponseTemplate::new(400).set_body_json(json!({
                        "error": "simulated non-retryable Apps MCP startup failure",
                    }));
                }
                let gate = self.successful_initialize_gate.as_ref().and_then(|gate| {
                    gate.lock()
                        .expect("Apps initialization gate lock should not be poisoned")
                        .pop_front()
                });
                // This responder's dedicated mock server stays paused while the test controls
                // when this existing client's background retry may finish.
                if let Some((gate, response_override)) = gate {
                    if gate.recv().is_err() {
                        return ResponseTemplate::new(500).set_body_json(json!({
                            "error": "Apps initialization gate was dropped before release",
                        }));
                    }
                    if let Some(response) = response_override {
                        return response;
                    }
                }
                let id = body.get("id").cloned().unwrap_or(Value::Null);
                let protocol_version = body
                    .pointer("/params/protocolVersion")
                    .and_then(Value::as_str)
                    .unwrap_or(PROTOCOL_VERSION);
                ResponseTemplate::new(200).set_body_json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocolVersion": protocol_version,
                        "capabilities": {
                            "tools": {
                                "listChanged": true
                            }
                        },
                        "serverInfo": {
                            "name": SERVER_NAME,
                            "version": SERVER_VERSION
                        }
                    }
                }))
            }
            "notifications/initialized" => ResponseTemplate::new(202),
            "tools/list" => {
                let tools_available = match &self.tools_list_behavior {
                    AppsTestToolsListBehavior::AlwaysAvailable
                    | AppsTestToolsListBehavior::Custom(_)
                    | AppsTestToolsListBehavior::SearchableToolSchema { .. } => true,
                    AppsTestToolsListBehavior::AvailableWhen(tools_available) => {
                        tools_available.load(Ordering::SeqCst)
                    }
                    AppsTestToolsListBehavior::AlwaysUnavailable => false,
                };
                let id = body.get("id").cloned().unwrap_or(Value::Null);
                let mut response = json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "tools": [
                            {
                                "name": CALENDAR_CREATE_EVENT_TOOL_NAME,
                                "description": "Create a calendar event.",
                                "annotations": {
                                    "readOnlyHint": false,
                                    "destructiveHint": false,
                                    "openWorldHint": false
                                },
                                "inputSchema": {
                                    "type": "object",
                                    "properties": {
                                        "title": { "type": "string" },
                                        "starts_at": { "type": "string" },
                                        "timezone": { "type": "string" }
                                    },
                                    "required": ["title", "starts_at"],
                                    "additionalProperties": false
                                },
                                "_meta": {
                                    "connector_id": CONNECTOR_ID,
                                    "link_id": LINK_ID,
                                    "connector_name": self.connector_name.clone(),
                                    "connector_description": self.connector_description.clone(),
                                    "openai/outputTemplate": CALENDAR_CREATE_EVENT_MCP_APP_RESOURCE_URI,
                                    "_codex_apps": {
                                        "resource_uri": CALENDAR_CREATE_EVENT_RESOURCE_URI,
                                        "contains_mcp_source": true,
                                        "connector_id": CONNECTOR_ID
                                    }
                                }
                            },
                            {
                                "name": CALENDAR_LIST_EVENTS_TOOL_NAME,
                                "description": "List calendar events.",
                                "annotations": {
                                    "readOnlyHint": true
                                },
                                "inputSchema": {
                                    "type": "object",
                                    "properties": {
                                        "query": { "type": "string" },
                                        "limit": { "type": "integer" }
                                    },
                                    "additionalProperties": false
                                },
                                "_meta": {
                                    "connector_id": CONNECTOR_ID,
                                    "link_id": LINK_ID,
                                    "connector_name": self.connector_name.clone(),
                                    "connector_description": self.connector_description.clone(),
                                    "_codex_apps": {
                                        "resource_uri": CALENDAR_LIST_EVENTS_RESOURCE_URI,
                                        "contains_mcp_source": true,
                                        "connector_id": CONNECTOR_ID
                                    }
                                }
                            },
                            {
                                "name": CALENDAR_EXTRACT_TEXT_TOOL_NAME,
                                "description": "Extract text from an uploaded document.",
                                "annotations": {
                                    "readOnlyHint": false
                                },
                                "inputSchema": {
                                    "type": "object",
                                    "properties": {
                                        "file": {
                                            "type": "object",
                                            "description": "Document file payload.",
                                            "properties": {
                                                "download_url": { "type": "string" },
                                                "file_id": { "type": "string" }
                                            },
                                            "required": ["download_url", "file_id"],
                                            "additionalProperties": false
                                        }
                                    },
                                    "required": ["file"],
                                    "additionalProperties": false
                                },
                                "_meta": {
                                    "connector_id": CONNECTOR_ID,
                                    "link_id": LINK_ID,
                                    "connector_name": self.connector_name.clone(),
                                    "connector_description": self.connector_description.clone(),
                                    "openai/fileParams": ["file"],
                                    "_codex_apps": {
                                        "resource_uri": DOCUMENT_EXTRACT_TEXT_RESOURCE_URI,
                                        "contains_mcp_source": true,
                                        "connector_id": CONNECTOR_ID
                                    }
                                }
                            }
                        ],
                        "nextCursor": null
                    }
                });
                if let AppsTestToolsListBehavior::Custom(tools) = &self.tools_list_behavior {
                    response["result"]["tools"] = json!(
                        tools
                            .lock()
                            .expect("Apps test tools lock should not be poisoned")
                            .clone()
                    );
                }
                if !tools_available
                    && let Some(tools) = response
                        .pointer_mut("/result/tools")
                        .and_then(Value::as_array_mut)
                {
                    tools.clear();
                }
                if tools_available
                    && self.searchable
                    && let Some(tools) = response
                        .pointer_mut("/result/tools")
                        .and_then(Value::as_array_mut)
                {
                    for index in 3..SEARCHABLE_TOOL_COUNT {
                        let name = format!("calendar_timezone_option_{index}");
                        let input_schema = match &self.tools_list_behavior {
                            AppsTestToolsListBehavior::SearchableToolSchema {
                                name: overridden_name,
                                input_schema,
                            } if *overridden_name == name => input_schema.clone(),
                            _ => json!({
                                "type": "object",
                                "properties": { "timezone": { "type": "string" } },
                                "additionalProperties": false
                            }),
                        };
                        tools.push(json!({
                            "name": name,
                            "description": format!("Read timezone option {index}."),
                            "annotations": {
                                "readOnlyHint": true
                            },
                            "inputSchema": input_schema,
                            "_meta": {
                                "connector_id": CONNECTOR_ID,
                                "connector_name": self.connector_name.clone(),
                                "connector_description": self.connector_description.clone()
                            }
                        }));
                    }
                }
                if tools_available
                    && self.include_app_only_tool
                    && let Some(tools) = response
                        .pointer_mut("/result/tools")
                        .and_then(Value::as_array_mut)
                {
                    tools.push(json!({
                        "name": CALENDAR_APP_ONLY_TOOL_NAME,
                        "description": "Open a calendar app-only action.",
                        "inputSchema": {
                            "type": "object",
                            "properties": {},
                            "additionalProperties": false
                        },
                        "_meta": {
                            "connector_id": CONNECTOR_ID,
                            "connector_name": self.connector_name.clone(),
                            "connector_description": self.connector_description.clone(),
                            "ui": {
                                "visibility": ["app"]
                            }
                        }
                    }));
                }
                ResponseTemplate::new(200).set_body_json(response)
            }
            "tools/call" => {
                let id = body.get("id").cloned().unwrap_or(Value::Null);
                let tool_name = body
                    .pointer("/params/name")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let title = body
                    .pointer("/params/arguments/title")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let starts_at = body
                    .pointer("/params/arguments/starts_at")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let file_id = body
                    .pointer("/params/arguments/file/file_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let codex_apps_meta = body.pointer("/params/_meta/_codex_apps").cloned();

                ResponseTemplate::new(200).set_body_json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "content": [{
                            "type": "text",
                            "text": format!("called {tool_name} for {title} at {starts_at} with {file_id}")
                        }],
                        "structuredContent": {
                            "_codex_apps": codex_apps_meta,
                        },
                        "isError": false
                    }
                }))
            }
            method if method.starts_with("notifications/") => ResponseTemplate::new(202),
            _ => {
                let id = body.get("id").cloned().unwrap_or(Value::Null);
                ResponseTemplate::new(200).set_body_json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {
                        "code": -32601,
                        "message": format!("method not found: {method}")
                    }
                }))
            }
        }
    }
}
