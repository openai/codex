use super::*;
use codex_tools::JsonSchema;
use pretty_assertions::assert_eq;
use std::collections::BTreeMap;

fn mcp_namespace_spec(tool: ResponsesApiTool) -> ToolSpec {
    ToolSpec::Namespace(ResponsesApiNamespace {
        name: "mcp_utils".to_string(),
        description: "Discover MCP resources and resource templates, and read resource contents."
            .to_string(),
        tools: vec![ResponsesApiNamespaceTool::Function(tool)],
    })
}

#[test]
fn list_mcp_resources_tool_matches_expected_spec() {
    assert_eq!(
        create_list_mcp_resources_tool(
            McpResourceToolNamespace::McpUtils,
            /*messages*/ None,
            /*include_environment_id*/ false,
        ),
        mcp_namespace_spec(ResponsesApiTool {
            name: "list_mcp_resources".to_string(),
            description: "Lists resources provided by MCP servers. Resources allow servers to share data that provides context to language models, such as files, database schemas, or application-specific information. Prefer resources over web search when possible.".to_string(),
            strict: false,
            defer_loading: None,
            parameters: JsonSchema::object(BTreeMap::from([
                    (
                        "server".to_string(),
                        JsonSchema::string(Some(
                                "MCP server name. Omit to list resources from every configured server."
                                    .to_string(),
                            ),),
                    ),
                    (
                        "cursor".to_string(),
                        JsonSchema::string(Some(
                                "Opaque cursor from a previous list_mcp_resources call; omit for the first page."
                                    .to_string(),
                            ),),
                    ),
                ]), /*required*/ None, Some(false.into())),
            output_schema: None,
        })
    );
}

#[test]
fn list_mcp_resource_templates_tool_matches_expected_spec() {
    assert_eq!(
        create_list_mcp_resource_templates_tool(
            McpResourceToolNamespace::McpUtils,
            /*messages*/ None,
            /*include_environment_id*/ false,
        ),
        mcp_namespace_spec(ResponsesApiTool {
            name: "list_mcp_resource_templates".to_string(),
            description: "Lists resource templates provided by MCP servers. Parameterized resource templates allow servers to share data that takes parameters and provides context to language models, such as files, database schemas, or application-specific information. Prefer resource templates over web search when possible.".to_string(),
            strict: false,
            defer_loading: None,
            parameters: JsonSchema::object(BTreeMap::from([
                    (
                        "server".to_string(),
                        JsonSchema::string(Some(
                                "MCP server name. Omit to list resource templates from every configured server."
                                    .to_string(),
                            ),),
                    ),
                    (
                        "cursor".to_string(),
                        JsonSchema::string(Some(
                                "Opaque cursor from a previous list_mcp_resource_templates call; omit for the first page."
                                    .to_string(),
                            ),),
                    ),
                ]), /*required*/ None, Some(false.into())),
            output_schema: None,
        })
    );
}

#[test]
fn read_mcp_resource_tool_matches_expected_spec() {
    assert_eq!(
        create_read_mcp_resource_tool(
            McpResourceToolNamespace::McpUtils,
            /*messages*/ None,
            /*include_environment_id*/ false,
            /*include_origin_call_id*/ true,
        ),
        mcp_namespace_spec(ResponsesApiTool {
            name: "read_mcp_resource".to_string(),
            description:
                "Read a specific resource from an MCP server given the server name and resource URI."
                    .to_string(),
            strict: false,
            defer_loading: None,
            parameters: JsonSchema::object(BTreeMap::from([
                    (
                        "server".to_string(),
                        JsonSchema::string(Some(
                                "MCP server name exactly as configured."
                                    .to_string(),
                            ),),
                    ),
                    (
                        "origin_call_id".to_string(),
                        JsonSchema::string(Some("For a resource_link with origin_call_id, copy that ID and URI and use server 'codex_apps'. Omit for listed resources.".to_string())),
                    ),
                    (
                        "uri".to_string(),
                        JsonSchema::string(Some(
                                "Resource URI from a resource listing or resource_link."
                                    .to_string(),
                            ),),
                    ),
                ]), Some(vec!["server".to_string(), "uri".to_string()]), Some(false.into())),
            output_schema: None,
        })
    );
}
