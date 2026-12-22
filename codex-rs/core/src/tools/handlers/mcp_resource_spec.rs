use codex_protocol::openai_models::ToolMessage;
use codex_tools::JsonSchema;
use codex_tools::ResponsesApiNamespace;
use codex_tools::ResponsesApiNamespaceTool;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use codex_tools::with_catalog_tool_message;
use std::collections::BTreeMap;

pub(crate) const MCP_RESOURCE_NAMESPACE: &str = "mcp_utils";
pub(crate) const DEFERRED_MCP_RESOURCE_TOOLS: &str = "deferred_mcp_resource_tools";
pub(super) const LIST_RESOURCES_TOOL_NAME: &str = "list_mcp_resources";
pub(super) const LIST_RESOURCE_TEMPLATES_TOOL_NAME: &str = "list_mcp_resource_templates";
pub(super) const READ_RESOURCE_TOOL_NAME: &str = "read_mcp_resource";

#[derive(Clone, Copy)]
pub(crate) enum McpResourceToolNamespace {
    Functions,
    McpUtils,
}

impl McpResourceToolNamespace {
    pub(super) fn tool_name(self, name: &str) -> ToolName {
        match self {
            Self::Functions => ToolName::plain(name),
            Self::McpUtils => ToolName::namespaced(MCP_RESOURCE_NAMESPACE, name),
        }
    }
}

pub(crate) fn mcp_resource_tool_namespace(name: &str) -> Option<&'static str> {
    matches!(
        name,
        LIST_RESOURCES_TOOL_NAME | LIST_RESOURCE_TEMPLATES_TOOL_NAME | READ_RESOURCE_TOOL_NAME
    )
    .then_some(MCP_RESOURCE_NAMESPACE)
}

pub(super) fn create_list_mcp_resources_tool(
    namespace: McpResourceToolNamespace,
    messages: Option<&ToolMessage>,
    include_environment_id: bool,
) -> ToolSpec {
    let properties = BTreeMap::from([
        (
            "server".to_string(),
            JsonSchema::string(Some(
                "MCP server name. Omit to list resources from every configured server.".to_string(),
            )),
        ),
        (
            "cursor".to_string(),
            JsonSchema::string(Some(
                "Opaque cursor from a previous list_mcp_resources call; omit for the first page."
                    .to_string(),
            )),
        ),
    ]);

    let tool = ResponsesApiTool {
        name: LIST_RESOURCES_TOOL_NAME.to_string(),
        description: "Lists resources provided by MCP servers. Resources allow servers to share data that provides context to language models, such as files, database schemas, or application-specific information. Prefer resources over web search when possible.".to_string(),
        strict: false,
        defer_loading: None,
        parameters: JsonSchema::object(properties, /*required*/ None, Some(false.into())),
        output_schema: None,
    };
    resource_tool_spec(
        namespace,
        with_catalog_tool_message(tool, messages),
        include_environment_id,
    )
}

pub(super) fn create_list_mcp_resource_templates_tool(
    namespace: McpResourceToolNamespace,
    messages: Option<&ToolMessage>,
    include_environment_id: bool,
) -> ToolSpec {
    let properties = BTreeMap::from([
        (
            "server".to_string(),
            JsonSchema::string(Some(
                "MCP server name. Omit to list resource templates from every configured server."
                    .to_string(),
            )),
        ),
        (
            "cursor".to_string(),
            JsonSchema::string(Some(
                "Opaque cursor from a previous list_mcp_resource_templates call; omit for the first page."
                    .to_string(),
            )),
        ),
    ]);

    let tool = ResponsesApiTool {
        name: LIST_RESOURCE_TEMPLATES_TOOL_NAME.to_string(),
        description: "Lists resource templates provided by MCP servers. Parameterized resource templates allow servers to share data that takes parameters and provides context to language models, such as files, database schemas, or application-specific information. Prefer resource templates over web search when possible.".to_string(),
        strict: false,
        defer_loading: None,
        parameters: JsonSchema::object(properties, /*required*/ None, Some(false.into())),
        output_schema: None,
    };
    resource_tool_spec(
        namespace,
        with_catalog_tool_message(tool, messages),
        include_environment_id,
    )
}

pub(super) fn create_read_mcp_resource_tool(
    namespace: McpResourceToolNamespace,
    messages: Option<&ToolMessage>,
    include_environment_id: bool,
    include_origin_call_id: bool,
) -> ToolSpec {
    let (server, uri) = if include_origin_call_id {
        (
            "MCP server name exactly as configured.",
            "Resource URI from a resource listing or resource_link.",
        )
    } else {
        (
            "MCP server name exactly as configured. Must match the 'server' field returned by list_mcp_resources.",
            "Resource URI to read. Must be one of the URIs returned by list_mcp_resources.",
        )
    };
    let properties = BTreeMap::from([
        (
            "server".to_string(),
            JsonSchema::string(Some(server.to_string())),
        ),
        ("uri".to_string(), JsonSchema::string(Some(uri.to_string()))),
    ]);

    let tool = ResponsesApiTool {
        name: READ_RESOURCE_TOOL_NAME.to_string(),
        description:
            "Read a specific resource from an MCP server given the server name and resource URI."
                .to_string(),
        strict: false,
        defer_loading: None,
        parameters: JsonSchema::object(
            properties,
            Some(vec!["server".to_string(), "uri".to_string()]),
            Some(false.into()),
        ),
        output_schema: None,
    };
    let mut tool = with_catalog_tool_message(tool, messages);
    if include_origin_call_id {
        tool.parameters.properties.get_or_insert_default().insert(
            "origin_call_id".to_string(),
            JsonSchema::string(Some("For a resource_link with origin_call_id, copy that ID and URI and use server 'codex_apps'. Omit for listed resources.".to_string())),
        );
    }
    resource_tool_spec(namespace, tool, include_environment_id)
}

fn resource_tool_spec(
    namespace: McpResourceToolNamespace,
    mut tool: ResponsesApiTool,
    include_environment_id: bool,
) -> ToolSpec {
    if include_environment_id {
        // Catalog schemas can replace the parameters, but cannot remove environment selection.
        tool.parameters
            .properties
            .get_or_insert_default()
            .insert(
                "environment_id".to_string(),
                JsonSchema::string(Some(
                    "Environment ID from resource listings or environment context. Use with a server name. Required for environment-owned servers when multiple environments are attached. Omit for shared servers.".to_string(),
                )),
            );
    }
    match namespace {
        McpResourceToolNamespace::Functions => ToolSpec::Function(tool),
        McpResourceToolNamespace::McpUtils => ToolSpec::Namespace(ResponsesApiNamespace {
            name: MCP_RESOURCE_NAMESPACE.to_string(),
            description:
                "Discover MCP resources and resource templates, and read resource contents."
                    .to_string(),
            tools: vec![ResponsesApiNamespaceTool::Function(tool)],
        }),
    }
}

#[cfg(test)]
#[path = "mcp_resource_spec_tests.rs"]
mod tests;
