use std::sync::Arc;

use super::*;
use crate::mcp_tool_exposure::tests::make_mcp_tool;
use crate::tools::handlers::DynamicToolHandler;
use crate::tools::handlers::McpHandler;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolRegistry;
use codex_protocol::dynamic_tools::DynamicToolFunctionSpec;
use codex_protocol::dynamic_tools::DynamicToolNamespaceSpec;
use codex_protocol::openai_models::IndirectDescriptionPrefixes;
use codex_protocol::openai_models::ToolMode;
use codex_tools::ToolExposure;
use codex_tools::coalesce_loadable_tool_specs;
use pretty_assertions::assert_eq;
use serde_json::json;

fn plugin(namespace: &str, name: &str, bytes: usize) -> McpHandler {
    let make = |padding| {
        let mut info = make_mcp_tool(
            namespace, name, namespace, name, /*connector_id*/ None,
            /*connector_name*/ None,
        );
        info.namespace_description = Some("Reports".into());
        info.tool.input_schema = Arc::new(rmcp::model::object(json!({
            "type": "object",
            "properties": {"report": {"type": "string", "enum": ["x".repeat(padding)]}}
        })));
        McpHandler::new_agent_plugin(info).unwrap()
    };
    let base = make(0).agent_plugin_spec_bytes().unwrap();
    let handler = make(bytes - base);
    assert_eq!(handler.agent_plugin_spec_bytes(), Some(bytes));
    handler
}

fn register(
    registry: &mut ToolRegistry,
    runtime: impl CoreToolRuntime + 'static,
) -> ToolSearchEntry {
    let entry = runtime.search_info().unwrap().entry;
    assert!(registry.register_external_with_exposure(Arc::new(runtime), ToolExposure::Deferred));
    entry
}

fn router(registry: ToolRegistry) -> ToolRouter {
    ToolRouter::from_parts(
        registry,
        Vec::new(),
        ToolMode::Direct,
        Default::default(),
        /*exec_definitions*/ None,
        /*tool_namespaces_info*/ None,
        &[],
    )
}

#[test]
fn preserves_rank_and_charges_each_prefixed_header_once() {
    let mut registry = ToolRegistry::default();
    let mut entries = vec![
        register(&mut registry, plugin("alpha", "one", /*bytes*/ 7_500)),
        register(&mut registry, plugin("beta", "report", /*bytes*/ 7_500)),
    ];
    for i in 2..=8 {
        entries.push(register(
            &mut registry,
            plugin("alpha", &format!("read{i}"), /*bytes*/ 7_500),
        ));
    }
    let router = router(registry);
    let config = IndirectDescriptionPrefixes {
        namespaces: Some([("alpha".into(), "g".repeat(1_000).into())].into()),
        ..Default::default()
    };
    let prefixes = IndirectNamespacePrefixes::new(Some(&config), [], []).unwrap();
    let mut budget = AgentPluginSearchBudget::default();
    let mut expected =
        coalesce_loadable_tool_specs(entries[..8].iter().map(ToolSearchEntry::to_loadable_spec));
    prefixes.apply_search(&mut expected);
    let results = coalesce_loadable_tool_specs(
        entries
            .iter()
            .filter_map(|entry| budget.select(entry, &router, &prefixes)),
    );
    assert_eq!(results, expected);
    assert_eq!(
        budget.bytes,
        results
            .iter()
            .map(|spec| serialized_json_bytes(spec).unwrap())
            .sum::<usize>()
    );

    // Another search has its own allowance, including for previously returned tools.
    let mut next = AgentPluginSearchBudget::default();
    assert!(next.select(&entries[8], &router, &prefixes).is_some());
    assert!(next.select(&entries[1], &router, &prefixes).is_some());
}

#[test]
fn deferred_metadata_and_dynamic_namespace_peers_do_not_change_eligibility() {
    let mut registry = ToolRegistry::default();
    let report = register(&mut registry, plugin("current", "report", /*bytes*/ 7_990));
    let dynamic = DynamicToolHandler::new_in_namespace(
        &DynamicToolNamespaceSpec {
            name: "current".into(),
            description: "Reports".into(),
            tools: vec![],
        },
        &DynamicToolFunctionSpec {
            name: "export".into(),
            description: "x".repeat(MAX_AGENT_PLUGIN_MCP_TOTAL_BYTES),
            input_schema: json!({"type":"object"}),
            output_schema: None,
            defer_loading: true,
        },
    )
    .unwrap();
    let export = register(&mut registry, dynamic);
    let router = router(registry);
    let prefixes = IndirectNamespacePrefixes::new(/*prefixes*/ None, [], []).unwrap();
    let mut budget = AgentPluginSearchBudget::default();
    let spec = budget.select(&report, &router, &prefixes).unwrap();
    assert_eq!(serialized_json_bytes(&spec).unwrap(), 8_011);
    assert!(budget.select(&export, &router, &prefixes).is_some());
    assert_eq!(budget.bytes, 8_011);
}
