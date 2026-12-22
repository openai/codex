use codex_mcp::McpServerKey;
use std::collections::HashMap;
use std::sync::Arc;

use codex_mcp::CODEX_APPS_MCP_SERVER_NAME;
use codex_mcp::McpPluginAttribution;
use codex_mcp::McpServerRegistration;
use codex_mcp::ResolvedMcpCatalog;
use codex_mcp::ToolInfo;
use codex_tools::ToolExposure;
use codex_tools::ToolName;
use pretty_assertions::assert_eq;
use rmcp::model::JsonObject;
use rmcp::model::MetaObject;
use rmcp::model::Tool;

use super::*;
use crate::config::CONFIG_TOML_FILE;
use crate::config::Config;
use crate::config::ConfigBuilder;
use crate::config::test_config;
use tempfile::tempdir;

pub(super) fn make_mcp_tool(
    server_name: &str,
    tool_name: &str,
    callable_namespace: &str,
    callable_name: &str,
    connector_id: Option<&str>,
    connector_name: Option<&str>,
) -> ToolInfo {
    ToolInfo {
        server_key: McpServerKey::unscoped(server_name),
        supports_parallel_tool_calls: false,
        server_origin: None,
        callable_name: callable_name.to_string(),
        callable_namespace: callable_namespace.to_string(),
        namespace_description: None,
        tool: Tool::new(
            tool_name.to_string(),
            format!("Test tool: {tool_name}"),
            Arc::new(JsonObject::default()),
        ),
        openai_file_input_optional_fields: Default::default(),
        connector_id: connector_id.map(str::to_string),
        connector_name: connector_name.map(str::to_string),
        plugin_display_names: Vec::new(),
    }
}

fn numbered_mcp_tools(count: usize) -> Vec<ToolInfo> {
    (0..count)
        .map(|index| {
            let tool_name = format!("tool_{index}");
            make_mcp_tool(
                "rmcp",
                &tool_name,
                "mcp__rmcp",
                &tool_name,
                /*connector_id*/ None,
                /*connector_name*/ None,
            )
        })
        .collect()
}

fn expected_runtimes(
    tools: &[ToolInfo],
    exposure: ToolExposure,
) -> HashMap<ToolName, ToolExposure> {
    tools
        .iter()
        .map(|tool| (tool.canonical_tool_name(), exposure))
        .collect()
}

fn runtimes_by_name(
    tools: &[ToolInfo],
    config: &Config,
    apps_enabled: bool,
    search_tool_enabled: bool,
) -> HashMap<ToolName, ToolExposure> {
    runtimes_by_name_with_catalog(
        tools,
        config,
        apps_enabled,
        &ResolvedMcpCatalog::default(),
        search_tool_enabled,
    )
}

fn runtimes_by_name_with_catalog(
    tools: &[ToolInfo],
    config: &Config,
    apps_enabled: bool,
    mcp_server_catalog: &ResolvedMcpCatalog,
    search_tool_enabled: bool,
) -> HashMap<ToolName, ToolExposure> {
    let mut handlers = HashMap::new();
    let mut registry = ToolRegistry::default();
    append_mcp_tools(
        tools,
        config,
        apps_enabled,
        mcp_server_catalog,
        search_tool_enabled,
        &mut handlers,
        &SharedMcpDefinitions::default(),
        &mut registry,
    );
    registry
        .entries()
        .map(|tool| (tool.runtime.tool_name(), tool.exposure))
        .collect()
}

#[tokio::test]
async fn agent_plugin_budget_hides_only_overflow_agent_tools() {
    let codex_home = tempdir().expect("tempdir should succeed");
    std::fs::write(
        codex_home.path().join(CONFIG_TOML_FILE),
        "[mcp_servers.agent]\ncommand = \"echo\"\n",
    )
    .expect("write config");
    let config = ConfigBuilder::default()
        .codex_home(codex_home.path().to_path_buf())
        .build()
        .await
        .expect("config should build");
    let agent_config = config.mcp_servers.get()["agent"].clone();
    let legacy_config = agent_config.clone();
    let second_config = agent_config.clone();
    let mut catalog = ResolvedMcpCatalog::builder();
    catalog.register(McpServerRegistration::from_plugin(
        "agent".to_string(),
        McpPluginAttribution::agent_plugin("agent@test".to_string(), "Agent".to_string()),
        /*plugin_order*/ 0,
        agent_config,
    ));
    catalog.register(McpServerRegistration::from_plugin(
        "legacy".to_string(),
        McpPluginAttribution::new("legacy@test".to_string(), "Legacy".to_string()),
        /*plugin_order*/ 1,
        legacy_config,
    ));
    catalog.register(McpServerRegistration::from_plugin(
        "second".to_string(),
        McpPluginAttribution::agent_plugin("second@test".to_string(), "Second".to_string()),
        /*plugin_order*/ 2,
        second_config,
    ));
    let catalog = catalog.build();
    let mut tools = (0..40)
        .map(|index| {
            let name = format!("tool_{index}");
            let mut tool = make_mcp_tool(
                "agent",
                &name,
                "mcp__agent",
                &name,
                /*connector_id*/ None,
                /*connector_name*/ None,
            );
            tool.namespace_description = Some("n".repeat(1_000));
            tool.tool.description = Some("d".repeat(1_000).into());
            tool
        })
        .collect::<Vec<_>>();
    let late = make_mcp_tool(
        "second",
        "open_report",
        "mcp__second",
        "open_report",
        /*connector_id*/ None,
        /*connector_name*/ None,
    );
    tools.push(late.clone());
    let oversized_name = "x".repeat(MAX_AGENT_PLUGIN_MCP_SPEC_BYTES);
    let oversized_agent_tool = make_mcp_tool(
        "agent",
        "oversized_agent_tool",
        "mcp__agent",
        &oversized_name,
        /*connector_id*/ None,
        /*connector_name*/ None,
    );
    tools.push(oversized_agent_tool.clone());
    let legacy_tool = make_mcp_tool(
        "legacy",
        "legacy_tool",
        "mcp__legacy",
        &oversized_name,
        /*connector_id*/ None,
        /*connector_name*/ None,
    );
    tools.push(legacy_tool.clone());
    for tool in &mut tools {
        tool.server_key = McpServerKey::in_environment(
            codex_config::DEFAULT_MCP_SERVER_ENVIRONMENT_ID,
            tool.server_name(),
        );
    }

    let runtimes = runtimes_by_name_with_catalog(
        &tools, &config, /*apps_enabled*/ false, &catalog, /*search_tool_enabled*/ false,
    );
    let searchable = runtimes_by_name_with_catalog(
        &tools, &config, /*apps_enabled*/ false, &catalog, /*search_tool_enabled*/ true,
    );
    // Every eligible tool is searchable. Only the original catalog can enter exec.
    for tool in tools[..40].iter().chain([&late]) {
        let name = tool.canonical_tool_name();
        assert!(searchable[&name].is_deferred());
        assert_eq!(
            searchable[&name].is_available_in_code_mode(),
            runtimes[&name] == ToolExposure::Direct,
        );
    }
    assert_eq!(
        searchable[&oversized_agent_tool.canonical_tool_name()],
        ToolExposure::Hidden
    );
    let agent_exposures = tools[..40]
        .iter()
        .map(|tool| runtimes[&tool.canonical_tool_name()])
        .collect::<Vec<_>>();

    assert!(agent_exposures.contains(&ToolExposure::Direct));
    assert!(agent_exposures.contains(&ToolExposure::Hidden));
    assert_eq!(
        runtimes[&oversized_agent_tool.canonical_tool_name()],
        ToolExposure::Hidden
    );
    assert_eq!(
        runtimes[&legacy_tool.canonical_tool_name()],
        ToolExposure::Direct
    );
}

fn with_visibility(mut tool: ToolInfo, visibility: &[&str]) -> ToolInfo {
    tool.tool.meta = Some(MetaObject(
        serde_json::json!({ "ui": { "visibility": visibility } })
            .as_object()
            .expect("metadata object")
            .clone(),
    ));
    tool
}

#[tokio::test]
async fn directly_exposes_effective_tool_sets_when_search_is_unavailable() {
    let config = test_config().await;
    let mcp_tools = numbered_mcp_tools(/*count*/ 2);

    let runtimes = runtimes_by_name(
        &mcp_tools, &config, /*apps_enabled*/ false, /*search_tool_enabled*/ false,
    );

    assert_eq!(
        runtimes,
        expected_runtimes(&mcp_tools, ToolExposure::Direct)
    );
}

#[tokio::test]
async fn cached_app_handlers_still_obey_current_apps_enablement_and_tool_policy() {
    let config = test_config().await;
    let codex_home = tempdir().expect("create restrictive config directory");
    std::fs::write(
        codex_home.path().join(CONFIG_TOML_FILE),
        "[apps.calendar]\ndefault_tools_enabled = false\n",
    )
    .expect("write restrictive app policy");
    let restricted_config = ConfigBuilder::without_managed_config_for_tests()
        .codex_home(codex_home.path().to_path_buf())
        .build()
        .await
        .expect("build restrictive app policy");
    let tools = [make_mcp_tool(
        CODEX_APPS_MCP_SERVER_NAME,
        "events/create",
        "mcp__codex_apps__calendar",
        "create",
        Some("calendar"),
        Some("Calendar"),
    )];
    let mut handlers = HashMap::new();
    let catalog = ResolvedMcpCatalog::default();
    let mut allowed_registry = ToolRegistry::default();
    let allowed = append_mcp_tools(
        &tools,
        &config,
        /*apps_enabled*/ true,
        &catalog,
        /*search_tool_enabled*/ false,
        &mut handlers,
        &SharedMcpDefinitions::default(),
        &mut allowed_registry,
    );
    let cached_handler = &allowed_registry
        .entries()
        .next()
        .expect("allowed app tool should be registered")
        .runtime;

    let mut disabled_registry = ToolRegistry::default();
    let disabled = append_mcp_tools(
        &tools,
        &config,
        /*apps_enabled*/ false,
        &catalog,
        /*search_tool_enabled*/ false,
        &mut handlers,
        &SharedMcpDefinitions::default(),
        &mut disabled_registry,
    );
    let mut restricted_registry = ToolRegistry::default();
    let restricted = append_mcp_tools(
        &tools,
        &restricted_config,
        /*apps_enabled*/ true,
        &catalog,
        /*search_tool_enabled*/ false,
        &mut handlers,
        &SharedMcpDefinitions::default(),
        &mut restricted_registry,
    );
    let mut restored_registry = ToolRegistry::default();
    let restored = append_mcp_tools(
        &tools,
        &config,
        /*apps_enabled*/ true,
        &catalog,
        /*search_tool_enabled*/ true,
        &mut handlers,
        &SharedMcpDefinitions::default(),
        &mut restored_registry,
    );
    let restored_handler = restored_registry
        .entries()
        .next()
        .expect("restored app tool should be registered");

    assert_eq!(allowed, HashSet::from([tools[0].canonical_tool_name()]));
    assert!(disabled.is_empty());
    assert!(restricted.is_empty());
    assert_eq!(restored, allowed);
    assert!(Arc::ptr_eq(cached_handler, &restored_handler.runtime));
    assert_eq!(restored_handler.exposure, ToolExposure::Deferred);
}

#[tokio::test]
async fn excludes_tools_hidden_from_model_exposure() {
    let config = test_config().await;
    let visible_tool = make_mcp_tool(
        "rmcp",
        "visible_tool",
        "mcp__rmcp",
        "visible_tool",
        /*connector_id*/ None,
        /*connector_name*/ None,
    );
    let hidden_tool = with_visibility(
        make_mcp_tool(
            "rmcp",
            "hidden_tool",
            "mcp__rmcp",
            "hidden_tool",
            /*connector_id*/ None,
            /*connector_name*/ None,
        ),
        &["app"],
    );
    let empty_visibility_tool = with_visibility(
        make_mcp_tool(
            "rmcp",
            "empty_visibility_tool",
            "mcp__rmcp",
            "empty_visibility_tool",
            /*connector_id*/ None,
            /*connector_name*/ None,
        ),
        &[],
    );
    let visible_app_tool = with_visibility(
        make_mcp_tool(
            CODEX_APPS_MCP_SERVER_NAME,
            "calendar_read",
            "mcp__codex_apps__calendar",
            "read",
            Some("calendar"),
            Some("Calendar"),
        ),
        &["app", "model"],
    );
    let hidden_app_tool = with_visibility(
        make_mcp_tool(
            CODEX_APPS_MCP_SERVER_NAME,
            "calendar_open",
            "mcp__codex_apps__calendar",
            "open",
            Some("calendar"),
            Some("Calendar"),
        ),
        &["app"],
    );
    let mcp_tools = vec![
        visible_tool.clone(),
        hidden_tool,
        empty_visibility_tool,
        visible_app_tool.clone(),
        hidden_app_tool,
    ];
    let runtimes = runtimes_by_name(
        &mcp_tools, &config, /*apps_enabled*/ true, /*search_tool_enabled*/ false,
    );

    assert_eq!(
        runtimes,
        expected_runtimes(&[visible_tool, visible_app_tool], ToolExposure::Direct)
    );
}

#[tokio::test]
async fn native_search_choice_only_hides_web_run_from_host_owned_apps() {
    let mut config = test_config().await;
    config.use_search_mcp = Some(false);
    let tool = make_mcp_tool(
        CODEX_APPS_MCP_SERVER_NAME,
        "search_service.web_run",
        "mcp__codex_apps__search",
        "_service_web_run",
        Some("connector_openai_search_service"),
        Some("Search"),
    );
    let server_config = codex_mcp::hosted_plugin_runtime_mcp_server_config(
        "https://chatgpt.com/backend-api",
        /*apps_mcp_product_sku*/ None,
        Some("test"),
    );
    let mut configured = ResolvedMcpCatalog::builder();
    configured.register(McpServerRegistration::from_config(
        CODEX_APPS_MCP_SERVER_NAME.to_string(),
        server_config.clone(),
    ));
    let mut hosted = ResolvedMcpCatalog::builder();
    hosted.register(McpServerRegistration::from_compatibility(
        CODEX_APPS_MCP_SERVER_NAME.to_string(),
        "test",
        server_config,
    ));

    assert_eq!(
        [configured.build(), hosted.build()].map(|catalog| {
            filter_codex_apps_mcp_tools(std::slice::from_ref(&tool), &config, &catalog).count()
        }),
        [1, 0],
    );
}

#[tokio::test]
async fn app_tool_registration_uses_trusted_catalog_metadata_and_preserves_source_order() {
    let config = test_config().await;
    let app_tool = make_mcp_tool(
        CODEX_APPS_MCP_SERVER_NAME,
        "calendar_list_events",
        "mcp__codex_apps__calendar",
        "list_events",
        Some("calendar"),
        Some("Calendar"),
    );
    let missing_connector_id = make_mcp_tool(
        CODEX_APPS_MCP_SERVER_NAME,
        "unknown_tool",
        "mcp__codex_apps__unknown",
        "unknown",
        /*connector_id*/ None,
        /*connector_name*/ None,
    );
    let mut synthetic_app_tool = make_mcp_tool(
        CODEX_APPS_MCP_SERVER_NAME,
        "gmail_batch_read_email",
        "mcp__codex_apps__gmail",
        "batch_read_email",
        Some("gmail"),
        Some("Gmail"),
    );
    synthetic_app_tool.tool.meta = Some(MetaObject(
        serde_json::json!({ "_codex_apps": { "synthetic_link": true } })
            .as_object()
            .expect("metadata should be an object")
            .clone(),
    ));
    let regular_tool = make_mcp_tool(
        "rmcp",
        "regular_tool",
        "mcp__rmcp",
        "regular_tool",
        /*connector_id*/ None,
        /*connector_name*/ None,
    );
    let mcp_tools = [
        app_tool.clone(),
        missing_connector_id,
        synthetic_app_tool.clone(),
        regular_tool.clone(),
    ];
    let mut handlers = HashMap::new();
    let mut registry = ToolRegistry::default();

    append_mcp_tools(
        &mcp_tools,
        &config,
        /*apps_enabled*/ true,
        &ResolvedMcpCatalog::default(),
        /*search_tool_enabled*/ false,
        &mut handlers,
        &SharedMcpDefinitions::default(),
        &mut registry,
    );

    let registered_names = registry
        .entries()
        .map(|entry| entry.runtime.tool_name())
        .collect::<Vec<_>>();
    assert_eq!(
        registered_names,
        vec![
            regular_tool.canonical_tool_name(),
            app_tool.canonical_tool_name(),
            synthetic_app_tool.canonical_tool_name(),
        ]
    );
    assert_eq!(
        runtimes_by_name(
            &mcp_tools, &config, /*apps_enabled*/ false, /*search_tool_enabled*/ false,
        ),
        expected_runtimes(&[regular_tool], ToolExposure::Direct)
    );
}

#[tokio::test]
async fn applies_per_tool_app_policy_across_the_exposure_build() {
    let codex_home = tempdir().expect("tempdir should succeed");
    std::fs::write(
        codex_home.path().join(CONFIG_TOML_FILE),
        r#"
[apps.calendar]
default_tools_enabled = false

[apps.calendar.tools."events/create"]
enabled = true
"#,
    )
    .expect("write config");
    let config = ConfigBuilder::default()
        .codex_home(codex_home.path().to_path_buf())
        .build()
        .await
        .expect("config should build");
    let enabled_tool = make_mcp_tool(
        CODEX_APPS_MCP_SERVER_NAME,
        "events/create",
        "mcp__codex_apps__calendar",
        "create",
        Some("calendar"),
        Some("Calendar"),
    );
    let disabled_tool = make_mcp_tool(
        CODEX_APPS_MCP_SERVER_NAME,
        "events/list",
        "mcp__codex_apps__calendar",
        "list",
        Some("calendar"),
        Some("Calendar"),
    );
    let mcp_tools = [enabled_tool.clone(), disabled_tool];
    let runtimes = runtimes_by_name(
        &mcp_tools, &config, /*apps_enabled*/ true, /*search_tool_enabled*/ false,
    );

    assert_eq!(
        runtimes,
        expected_runtimes(&[enabled_tool], ToolExposure::Direct)
    );
}

#[tokio::test]
async fn defers_effective_tool_sets_when_search_is_available() {
    let config = test_config().await;
    let mcp_tools = numbered_mcp_tools(/*count*/ 2);

    let runtimes = runtimes_by_name(
        &mcp_tools, &config, /*apps_enabled*/ false, /*search_tool_enabled*/ true,
    );

    assert_eq!(
        runtimes,
        expected_runtimes(&mcp_tools, ToolExposure::Deferred)
    );
}

#[tokio::test]
async fn defers_apps_and_non_app_mcp_tools() {
    let config = test_config().await;
    let mcp_tools = vec![
        make_mcp_tool(
            "rmcp",
            "tool",
            "mcp__rmcp",
            "tool",
            /*connector_id*/ None,
            /*connector_name*/ None,
        ),
        make_mcp_tool(
            CODEX_APPS_MCP_SERVER_NAME,
            "calendar_create_event",
            "mcp__codex_apps__calendar",
            "_create_event",
            Some("calendar"),
            Some("Calendar"),
        ),
    ];
    let runtimes = runtimes_by_name(
        &mcp_tools, &config, /*apps_enabled*/ true, /*search_tool_enabled*/ true,
    );

    assert_eq!(
        runtimes,
        expected_runtimes(&mcp_tools, ToolExposure::Deferred)
    );
}
