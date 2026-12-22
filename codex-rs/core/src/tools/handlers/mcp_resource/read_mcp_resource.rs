use crate::function_tool::FunctionCallError;
use crate::tools::context::ToolEnvironments;
use crate::tools::context::ToolInvocation;
use crate::tools::handlers::mcp_resource_spec::McpResourceToolNamespace;
use crate::tools::handlers::mcp_resource_spec::READ_RESOURCE_TOOL_NAME;
use crate::tools::handlers::mcp_resource_spec::create_read_mcp_resource_tool;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;
use codex_protocol::openai_models::ToolMessage;
use codex_protocol::protocol::McpInvocation;
use codex_tools::ToolName;
use codex_tools::ToolSpec;

use rmcp::model::ReadResourceRequestParams;

use super::ReadResourceArgs;
use super::ReadResourcePayload;
use super::ResourceOperation;
use super::resolve_resource_server;
use super::resource_arguments;
use super::resource_environments;
use super::run_resource_operation;

pub struct ReadMcpResourceHandler {
    namespace: McpResourceToolNamespace,
    spec: ToolSpec,
    include_origin_call_id: bool,
}

impl ToolExecutor<ToolInvocation> for ReadMcpResourceHandler {
    fn tool_name(&self) -> ToolName {
        self.namespace.tool_name(READ_RESOURCE_TOOL_NAME)
    }

    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        true
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(self.handle_call(invocation))
    }
}

impl ReadMcpResourceHandler {
    pub(crate) fn new(
        namespace: McpResourceToolNamespace,
        messages: Option<&ToolMessage>,
        include_environment_id: bool,
        include_origin_call_id: bool,
    ) -> Self {
        Self {
            namespace,
            include_origin_call_id,
            spec: create_read_mcp_resource_tool(
                namespace,
                messages,
                include_environment_id,
                include_origin_call_id,
            ),
        }
    }

    async fn handle_call(
        &self,
        invocation: ToolInvocation,
    ) -> Result<Box<dyn crate::tools::context::ToolOutput>, FunctionCallError> {
        let ToolInvocation {
            session,
            step_context,
            call_id,
            payload,
            ..
        } = invocation;
        let mcp = &step_context.mcp;

        let arguments = resource_arguments(&payload)?;
        let ReadResourceArgs {
            server,
            uri,
            origin_call_id,
            environment_id,
        } = ReadResourceArgs::parse(arguments.clone())?;
        let server_key = resolve_resource_server(&step_context, &server, environment_id.as_deref());

        let invocation = McpInvocation {
            server: server.clone(),
            environment_id: server_key
                .as_ref()
                .ok()
                .and_then(|key| key.scoped_environment_id())
                .map(str::to_owned),
            tool: READ_RESOURCE_TOOL_NAME.to_string(),
            arguments: arguments.clone(),
        };

        run_resource_operation(&session, &step_context, &call_id, invocation, async {
            let server_key = server_key?;
            let params = ReadResourceRequestParams::new(uri.clone());
            let result = if let Some(origin_call_id) = origin_call_id {
                if !self.include_origin_call_id
                    || server_key
                        != &codex_mcp::McpServerKey::unscoped(codex_mcp::CODEX_APPS_MCP_SERVER_NAME)
                {
                    return Err(FunctionCallError::RespondToModel(
                        "origin_call_id requires codex_apps".to_string(),
                    ));
                }
                session
                    .services
                    .mcp_runtime
                    .read_resource_link(session.thread_id, &origin_call_id, params)
                    .await
            } else {
                mcp.read_resource(server_key, params).await
            }
            .map_err(|err| {
                FunctionCallError::RespondToModel(format!("resources/read failed: {err:#}"))
            })?;
            Ok(ReadResourcePayload {
                server: server_key.name().to_owned(),
                environment_id: mcp
                    .config()
                    .mcp_server_catalog
                    .exposure()
                    .environment_id(server_key)
                    .map(str::to_owned),
                uri,
                result,
            })
        })
        .await
    }
}

impl CoreToolRuntime for ReadMcpResourceHandler {
    fn environments_for_input(
        &self,
        invocation: &ToolInvocation,
    ) -> Result<ToolEnvironments, FunctionCallError> {
        resource_environments(invocation, ResourceOperation::Read)
    }
}
