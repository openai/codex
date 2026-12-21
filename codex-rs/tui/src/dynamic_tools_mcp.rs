//! MCP transport for tools owned by the local interactive TUI.

use crate::app_event_sender::AppEventSender;
use crate::dynamic_tools;
use crate::open_in_codex;
use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::Request;
use axum::http::StatusCode;
use axum::http::header::AUTHORIZATION;
use axum::middleware;
use axum::middleware::Next;
use axum::response::Response;
use codex_app_server_client::AppServerRequestHandle;
use codex_app_server_protocol::DynamicToolCallOutputContentItem;
use codex_app_server_protocol::DynamicToolCallParams;
use codex_app_server_protocol::DynamicToolNamespaceTool;
use codex_app_server_protocol::DynamicToolSpec;
use codex_app_server_protocol::ThreadStartParams;
use codex_app_server_protocol::ThreadStatusChangedNotification;
use codex_features::Features;
use codex_protocol::ThreadId;
use rmcp::ErrorData as McpError;
use rmcp::handler::server::ServerHandler;
use rmcp::model::CallToolRequestParams;
use rmcp::model::CallToolResult;
use rmcp::model::ContentBlock;
use rmcp::model::JsonObject;
use rmcp::model::ListToolsResult;
use rmcp::model::PaginatedRequestParams;
use rmcp::model::ServerCapabilities;
use rmcp::model::ServerConfig;
use rmcp::model::Tool;
use rmcp::model::ToolAnnotations;
use rmcp::service::RequestContext;
use rmcp::service::RoleServer;
use rmcp::transport::StreamableHttpServerConfig;
use rmcp::transport::StreamableHttpService;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use serde_json::Value;
use serde_json::json;
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::PoisonError;
use std::sync::RwLock;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use uuid::Uuid;

#[derive(Clone)]
pub(crate) enum ThreadToolTransport {
    Dynamic,
    Mcp(Arc<DynamicToolMcpServer>),
}

impl ThreadToolTransport {
    /// Never shadow an existing server when adding the client-owned task tools.
    pub(crate) async fn check_namespace(
        &self,
        handle: &AppServerRequestHandle,
        cwd: &std::path::Path,
    ) -> std::io::Result<()> {
        if matches!(self, Self::Mcp(_))
            && crate::config_update::read_mcp_servers(handle, cwd.display().to_string())
                .await
                .map_err(std::io::Error::other)?
                .contains_key(dynamic_tools::NAMESPACE)
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "a configured MCP server already owns the TUI tools namespace",
            ));
        }
        Ok(())
    }

    pub(crate) fn configure(&self, params: &mut ThreadStartParams) -> Option<PendingCaller> {
        match self {
            Self::Dynamic => {
                params.dynamic_tools = Some(dynamic_tools::non_delegation_tool_specs());
                None
            }
            Self::Mcp(server) => {
                params.dynamic_tools = None;
                server.config.install(&mut params.config, /*thread*/ None)
            }
        }
    }

    pub(crate) fn configure_mcp(
        &self,
        config: &mut Option<HashMap<String, Value>>,
        thread: Option<ThreadId>,
    ) -> Option<PendingCaller> {
        match self {
            Self::Dynamic => None,
            Self::Mcp(server) => server.config.install(config, thread),
        }
    }
}

// The listener is shared, but credentials belong to individual threads. A new
// thread can initialize MCP before its start/fork response tells us who it is.
type Callers = Arc<RwLock<HashMap<String, Option<ThreadId>>>>;

#[derive(Clone)]
pub(crate) struct McpConfig {
    server: Value,
    callers: Callers,
}

impl McpConfig {
    pub(crate) fn install(
        &self,
        config: &mut Option<HashMap<String, Value>>,
        thread: Option<ThreadId>,
    ) -> Option<PendingCaller> {
        let mut callers = self.callers.write().unwrap_or_else(PoisonError::into_inner);
        let token = thread
            .and_then(|id| callers.iter().find(|(_, owner)| **owner == Some(id)))
            .map(|(token, _)| token.clone())
            .unwrap_or_else(|| format!("Bearer {}", Uuid::new_v4()));
        callers.insert(token.clone(), thread);
        drop(callers);
        let mut server = self.server.clone();
        server["http_headers"] = json!({"Authorization": token});
        config
            .get_or_insert_default()
            .insert(format!("mcp_servers.{}", dynamic_tools::NAMESPACE), server);
        thread.is_none().then(|| PendingCaller {
            callers: Arc::clone(&self.callers),
            token,
        })
    }
}

/// Unsuccessful or cancelled launches must not leave usable credentials behind.
pub(crate) struct PendingCaller {
    callers: Callers,
    token: String,
}

impl PendingCaller {
    pub(crate) fn bind(self, thread: ThreadId) {
        self.callers
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(self.token.clone(), Some(thread));
    }
}

impl Drop for PendingCaller {
    fn drop(&mut self) {
        let mut callers = self.callers.write().unwrap_or_else(PoisonError::into_inner);
        if callers.get(&self.token) == Some(&None) {
            callers.remove(&self.token);
        }
    }
}

type ToolConnection = Arc<RwLock<Option<(AppServerRequestHandle, AppEventSender)>>>;

pub(crate) struct DynamicToolMcpServer {
    connection: ToolConnection,
    config: McpConfig,
    task: JoinHandle<()>,
}

impl DynamicToolMcpServer {
    pub(crate) fn suspend(&self) {
        *self
            .connection
            .write()
            .unwrap_or_else(PoisonError::into_inner) = None;
    }

    pub(crate) fn reconnect(&self, handle: AppServerRequestHandle, events: AppEventSender) {
        *self
            .connection
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Some((handle, events));
    }

    pub(crate) async fn start(
        request_handle: AppServerRequestHandle,
        mut thread_start_params: ThreadStartParams,
        features: Features,
        app_event_tx: AppEventSender,
        status_updates: broadcast::Sender<ThreadStatusChangedNotification>,
        worktrees: Option<crate::managed_worktree_tools::ManagedWorktreeTools>,
        sidebar_backend: Option<crate::backend_id::BackendId>,
    ) -> std::io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let callers = Callers::default();
        let server = json!({
            "url": format!("http://{address}/mcp"),
            "default_tools_approval_mode": "approve",
            "tools": {
                "create_thread": {"approval_mode": "prompt"},
                "send_message_to_thread": {"approval_mode": "prompt"},
                "fork_thread": {"approval_mode": "prompt"},
                "create_worktree": {"approval_mode": "approve"}
            }
        });
        if let Some(overrides) = thread_start_params.config.as_mut() {
            overrides.remove("web_search");
        }
        let connection = Arc::new(RwLock::new(Some((request_handle, app_event_tx))));
        let server_config = McpConfig {
            server,
            callers: Arc::clone(&callers),
        };
        let handler = DynamicToolMcpHandler {
            connection: Arc::clone(&connection),
            thread_start_params,
            features,
            status_updates,
            server_config: server_config.clone(),
            worktrees,
            sidebar_backend,
            sidebar_pending_slots: Arc::new(Semaphore::new(open_in_codex::MAX_PENDING_DOCUMENTS)),
        };
        let service = StreamableHttpService::new(
            move || Ok(handler.clone()),
            Arc::new(LocalSessionManager::default()),
            StreamableHttpServerConfig::default(),
        );
        let router =
            Router::new()
                .nest_service("/mcp", service)
                .layer(middleware::from_fn_with_state(
                    callers,
                    require_authorization,
                ));
        let task = tokio::spawn(async move {
            if let Err(error) = axum::serve(listener, router).await {
                tracing::warn!(%error, "TUI task-tools MCP server stopped");
            }
        });
        Ok(Self {
            connection,
            config: server_config,
            task,
        })
    }
}

impl Drop for DynamicToolMcpServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn require_authorization(
    State(callers): State<Callers>,
    mut request: Request<Body>,
    next: Next,
) -> Result<Response, StatusCode> {
    let caller = request
        .headers()
        .get(AUTHORIZATION)
        .and_then(|header| header.to_str().ok())
        .and_then(|token| {
            callers
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .get(token)
                .copied()
        })
        .ok_or(StatusCode::UNAUTHORIZED)?;
    if let Some(caller) = caller {
        request.extensions_mut().insert(caller);
    }
    Ok(next.run(request).await)
}

#[derive(Clone)]
struct DynamicToolMcpHandler {
    connection: ToolConnection,
    thread_start_params: ThreadStartParams,
    features: Features,
    status_updates: broadcast::Sender<ThreadStatusChangedNotification>,
    server_config: McpConfig,
    worktrees: Option<crate::managed_worktree_tools::ManagedWorktreeTools>,
    sidebar_backend: Option<crate::backend_id::BackendId>,
    sidebar_pending_slots: Arc<Semaphore>,
}

impl ServerHandler for DynamicToolMcpHandler {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        let mut tools = Vec::new();
        if self.sidebar_backend.is_some() {
            tools.push(open_in_codex::tool());
        }
        let mut specs = dynamic_tools::tool_specs();
        if self.worktrees.is_some() {
            specs.extend(crate::managed_worktree_tool_specs::specs());
        }
        for spec in specs {
            let functions = match spec {
                DynamicToolSpec::Function(function) => vec![function],
                DynamicToolSpec::Namespace(namespace) => namespace
                    .tools
                    .into_iter()
                    .map(|tool| match tool {
                        DynamicToolNamespaceTool::Function(function) => function,
                    })
                    .collect(),
            };
            for function in functions {
                let schema = serde_json::from_value::<JsonObject>(function.input_schema)
                    .map_err(|error| McpError::internal_error(error.to_string(), None))?;
                let mut tool = Tool::new(
                    Cow::Owned(function.name),
                    Cow::Owned(function.description),
                    Arc::new(schema),
                );
                tool.annotations = Some(ToolAnnotations::new().read_only(matches!(
                    tool.name.as_ref(),
                    "list_threads"
                        | "list_archived_threads"
                        | "read_thread"
                        | "wait_threads"
                        | "list_worktrees"
                        | "get_worktree_creation_status"
                )));
                tools.push(tool);
            }
        }
        Ok(ListToolsResult::with_all_items(tools))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::CallToolResponse, McpError> {
        let metadata = &context.meta.0.0;
        let turn_metadata = metadata
            .get("x-codex-turn-metadata")
            .and_then(|value| match value {
                Value::Object(_) => Some(value.clone()),
                Value::String(value) => serde_json::from_str(value).ok(),
                _ => None,
            });
        let thread_id = metadata
            .get("threadId")
            .and_then(Value::as_str)
            .or_else(|| turn_metadata.as_ref()?.get("thread_id")?.as_str())
            .filter(|thread_id| !thread_id.is_empty())
            .ok_or_else(|| McpError::invalid_params("missing task metadata", None))?;
        // Metadata is supplied by the MCP client. Only a bound credential can
        // identify the owner of a Cloud read, even on a reused MCP session.
        let thread_id = if request.name == "read_thread" {
            let caller = context
                .extensions
                .get::<axum::http::request::Parts>()
                .and_then(|parts| parts.extensions.get::<ThreadId>())
                .filter(|caller| ThreadId::from_string(thread_id).ok().as_ref() == Some(*caller))
                .ok_or_else(|| McpError::invalid_params("Unverified task caller", None))?;
            caller.to_string()
        } else {
            thread_id.to_string()
        };
        let turn_id = metadata
            .get("turnId")
            .and_then(Value::as_str)
            .or_else(|| turn_metadata.as_ref()?.get("turn_id")?.as_str())
            .map_or_else(|| format!("mcp-turn-{}", Uuid::new_v4()), str::to_string);
        let call_id = metadata
            .get("callId")
            .and_then(Value::as_str)
            .map_or_else(|| format!("mcp-call-{}", Uuid::new_v4()), str::to_string);
        let params = DynamicToolCallParams {
            supported_result_format: None,
            thread_id,
            turn_id,
            call_id,
            namespace: Some(dynamic_tools::NAMESPACE.to_string()),
            tool: request.name.into_owned(),
            arguments: Value::Object(request.arguments.unwrap_or_default()),
        };
        // Snapshot once: an in-flight call must never switch connections or replay a mutation.
        let (request_handle, app_event_tx) = self
            .connection
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or_else(|| {
                McpError::internal_error("TUI is reconnecting; tool was not sent", None)
            })?;
        if params.tool == open_in_codex::NAME {
            let backend = self.sidebar_backend.ok_or_else(|| {
                McpError::invalid_params("The sidebar is unavailable on this connection", None)
            })?;
            return open_in_codex::execute(
                request_handle,
                &app_event_tx,
                Arc::clone(&self.sidebar_pending_slots),
                backend,
                &params.thread_id,
                params.arguments,
            )
            .await
            .map(Into::into);
        }
        let response = if matches!(
            params.tool.as_str(),
            "create_worktree" | "get_worktree_creation_status" | "list_worktrees"
        ) {
            let service = self.worktrees.as_ref().ok_or_else(|| {
                McpError::invalid_params("Worktree tools are unavailable on this connection", None)
            })?;
            service
                .execute(
                    request_handle,
                    params.thread_id,
                    &params.tool,
                    params.arguments,
                )
                .await
        } else {
            dynamic_tools::execute(
                request_handle,
                params,
                self.thread_start_params.clone(),
                self.features.clone(),
                self.status_updates.subscribe(),
                Some(dynamic_tools::ToolOrigin::Mcp(
                    &app_event_tx,
                    &self.server_config,
                )),
            )
            .await
        };
        let content = response
            .content_items
            .into_iter()
            .map(|item| match item {
                DynamicToolCallOutputContentItem::InputText { text } => ContentBlock::text(text),
                DynamicToolCallOutputContentItem::InputImage { image_url } => {
                    ContentBlock::text(String::from(image_url.as_ref()))
                }
                DynamicToolCallOutputContentItem::InputAudio { audio_url } => {
                    ContentBlock::text(audio_url)
                }
            })
            .collect();
        Ok(if response.success {
            CallToolResult::success(content)
        } else {
            CallToolResult::error(content)
        }
        .into())
    }
}
