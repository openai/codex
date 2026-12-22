use crate::session::tests::update_turn_settings_for_test;
use codex_mcp::McpServerKey;
use std::collections::BTreeMap;
use std::sync::Arc;

use codex_features::Feature;
use codex_login::AuthManager;
use codex_login::CodexAuth;
use codex_mcp::ToolInfo;
use codex_model_provider::create_model_provider;
use codex_model_provider_info::AMAZON_BEDROCK_GPT_5_5_MODEL_ID;
use codex_model_provider_info::AMAZON_BEDROCK_GPT_5_6_LUNA_MODEL_ID;
use codex_model_provider_info::AMAZON_BEDROCK_GPT_5_6_SOL_MODEL_ID;
use codex_model_provider_info::AMAZON_BEDROCK_PROVIDER_ID;
use codex_model_provider_info::ModelProviderInfo;
use codex_protocol::AgentPath;
use codex_protocol::ThreadId;
use codex_protocol::config_types::WebSearchMode;
use codex_protocol::dynamic_tools::DynamicToolSpec;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::openai_models::ApplyPatchToolType;
use codex_protocol::openai_models::ConfigShellToolType;
use codex_protocol::openai_models::InputModality;
use codex_protocol::openai_models::ModelInfo;
use codex_protocol::openai_models::ToolMode;
use codex_protocol::openai_models::WebSearchToolType;
use codex_protocol::protocol::MultiAgentVersion;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use codex_tools::DiscoverablePluginInfo;
use codex_tools::DiscoverableTool;
use codex_tools::ResponsesApiNamespaceTool;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolCall as ExtensionToolCall;
use codex_tools::ToolExecutor;
use codex_tools::ToolExposure;
use codex_tools::ToolName;
use codex_tools::ToolOutput;
use codex_tools::ToolSpec;
use pretty_assertions::assert_eq;
use serde_json::json;

use crate::WaitForEnvironmentToolConfig;
use crate::config::CurrentTimeReminderConfig;
use crate::environment_selection::EnvironmentAttachment;
use crate::responses_metadata::TurnToolFunctionInfo;
use crate::responses_metadata::TurnToolNamespacesInfo;
use crate::responses_metadata::TurnToolSource;
use crate::session::step_context::StepContext;
use crate::session::tests::make_session_and_context;
use crate::session::tests::mcp_config_for_test;
use crate::session::turn_context::TurnContext;
use crate::tools::handlers::ENVIRONMENT_ID_DESCRIPTION;
use crate::tools::handlers::LEGACY_ENVIRONMENT_ID_DESCRIPTION;
use crate::tools::handlers::McpHandler;
use crate::tools::handlers::ToolSearchHandlerCache;
use crate::tools::handlers::WaitForEnvironmentHandler;
use crate::tools::handlers::multi_agents_spec::MULTI_AGENT_V1_NAMESPACE;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::RegisteredTool;
use crate::tools::router::ToolRouter;
use crate::tools::router::ToolSuggestCandidates;
use crate::tools::router::ToolSuggestPresentation;
use crate::tools::spec_plan::append_source_tools;
use crate::tools::spec_plan::build_core_tool_registry;

const MULTI_AGENT_V2_NAMESPACE: &str = "collaboration";

#[derive(Default)]
struct ToolPlanInputs {
    tool_runtimes: Vec<RegisteredTool>,
    tool_suggest_candidates: Option<ToolSuggestCandidates>,
    extension_tool_executors: Vec<Arc<dyn ToolExecutor>>,
    wait_for_environment_tool_config: Option<Arc<WaitForEnvironmentToolConfig>>,
    dynamic_tools: Vec<DynamicToolSpec>,
}

#[derive(Debug, PartialEq)]
struct ToolPlanProbe {
    visible_specs: Vec<ToolSpec>,
    visible_names: Vec<String>,
    namespace_functions: BTreeMap<String, Vec<String>>,
    registered_names: Vec<String>,
    exposures: BTreeMap<String, ToolExposure>,
    tool_namespaces_info: Option<TurnToolNamespacesInfo>,
    code_mode_tool_names: BTreeMap<String, ToolName>,
    tool_mode: ToolMode,
    requires_code_mode_worker: bool,
    has_terminal_controls: bool,
    can_manage_children: bool,
}

impl ToolPlanProbe {
    fn from_router(router: ToolRouter) -> Self {
        let visible_specs = router.model_visible_specs().to_vec();
        let visible_names = visible_specs
            .iter()
            .map(|spec| spec.name().to_string())
            .collect::<Vec<_>>();
        let namespace_functions = visible_specs
            .iter()
            .filter_map(|spec| match spec {
                ToolSpec::Namespace(namespace) => Some((
                    namespace.name.clone(),
                    namespace
                        .tools
                        .iter()
                        .map(|tool| match tool {
                            ResponsesApiNamespaceTool::Function(tool) => tool.name.clone(),
                            ResponsesApiNamespaceTool::Custom(tool) => tool.name.clone(),
                        })
                        .collect::<Vec<_>>(),
                )),
                ToolSpec::Function(_)
                | ToolSpec::ToolSearch { .. }
                | ToolSpec::WebSearch { .. }
                | ToolSpec::Freeform(_) => None,
            })
            .collect::<BTreeMap<_, _>>();
        let registered_tool_names = router.registered_tool_names_for_test();
        let registered_names = registered_tool_names
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        let exposures = registered_tool_names
            .iter()
            .filter_map(|name| {
                router
                    .tool_exposure_for_test(name)
                    .map(|exposure| (name.to_string(), exposure))
            })
            .collect::<BTreeMap<_, _>>();

        Self {
            visible_specs,
            visible_names,
            namespace_functions,
            registered_names,
            exposures,
            tool_namespaces_info: router.tool_namespaces_info().cloned(),
            code_mode_tool_names: router.code_mode_tool_names().clone(),
            tool_mode: router.tool_mode(),
            requires_code_mode_worker: router.requires_code_mode_worker(),
            has_terminal_controls: router.has_terminal_controls(),
            can_manage_children: router.can_manage_children(),
        }
    }

    fn assert_visible_contains(&self, expected: &[&str]) {
        for name in expected {
            assert!(
                self.visible_names.iter().any(|visible| visible == name),
                "expected visible tool `{name}` in {:?}",
                self.visible_names
            );
        }
    }

    fn assert_visible_lacks(&self, expected_absent: &[&str]) {
        for name in expected_absent {
            assert!(
                !self.visible_names.iter().any(|visible| visible == name),
                "expected visible tool `{name}` to be absent from {:?}",
                self.visible_names
            );
        }
    }

    fn assert_registered_contains(&self, expected: &[&str]) {
        for name in expected {
            assert!(
                self.registered_names
                    .iter()
                    .any(|registered| registered == name),
                "expected registered tool `{name}` in {:?}",
                self.registered_names
            );
        }
    }

    fn assert_registered_lacks(&self, expected_absent: &[&str]) {
        for name in expected_absent {
            assert!(
                !self
                    .registered_names
                    .iter()
                    .any(|registered| registered == name),
                "expected registered tool `{name}` to be absent from {:?}",
                self.registered_names
            );
        }
    }

    fn namespace_function_names(&self, namespace: &str) -> &[String] {
        self.namespace_functions
            .get(namespace)
            .map_or(&[], Vec::as_slice)
    }

    fn visible_spec(&self, name: &str) -> &ToolSpec {
        self.visible_specs
            .iter()
            .find(|spec| spec.name() == name)
            .unwrap_or_else(|| panic!("expected visible spec `{name}` in {:?}", self.visible_names))
    }

    fn exposure(&self, name: &str) -> ToolExposure {
        *self
            .exposures
            .get(name)
            .unwrap_or_else(|| panic!("expected registered tool `{name}`"))
    }
}

async fn probe_with(
    configure_turn: impl FnOnce(&mut TurnContext),
    inputs: ToolPlanInputs,
) -> ToolPlanProbe {
    let (_session, mut turn) = make_session_and_context().await;
    configure_turn(&mut turn);
    ToolPlanProbe::from_router(plan_with_model(&turn, turn.model_info(), inputs))
}

fn plan_with_model(
    turn: &TurnContext,
    model_info: &ModelInfo,
    inputs: ToolPlanInputs,
) -> ToolRouter {
    let mcp = codex_mcp::McpBinding::empty(mcp_config_for_test(&turn.config));
    let mut registry = build_core_tool_registry(
        turn,
        model_info,
        &turn.initial_environments,
        &mcp,
        inputs.tool_suggest_candidates.as_ref(),
        inputs.wait_for_environment_tool_config.as_ref(),
    );
    let hosted_specs = append_source_tools(
        turn,
        model_info,
        &mut registry,
        inputs.tool_runtimes,
        inputs.extension_tool_executors,
        &inputs.dynamic_tools,
    );
    ToolRouter::from_registry(
        turn,
        model_info,
        registry,
        hosted_specs,
        &Default::default(),
    )
}

async fn probe(configure_turn: impl FnOnce(&mut TurnContext)) -> ToolPlanProbe {
    probe_with(configure_turn, ToolPlanInputs::default()).await
}

fn set_feature(turn: &mut TurnContext, feature: Feature, enabled: bool) {
    let mut config = (*turn.config).clone();
    if enabled {
        config
            .features
            .enable(feature)
            .expect("test feature should be enableable in config");
    } else {
        config
            .features
            .disable(feature)
            .expect("test feature should be disableable in config");
    }
    turn.multi_agent_version = config.multi_agent_version_from_features();
    turn.config = Arc::new(config);
}

fn set_features(turn: &mut TurnContext, features: &[Feature]) {
    for feature in features {
        set_feature(turn, *feature, /*enabled*/ true);
    }
}

fn update_config(turn: &mut TurnContext, update: impl FnOnce(&mut crate::config::Config)) {
    let mut config = (*turn.config).clone();
    update(&mut config);
    turn.config = Arc::new(config);
}

fn set_web_search_mode(turn: &mut TurnContext, mode: WebSearchMode) {
    update_config(turn, |config| {
        config
            .web_search_mode
            .set(mode)
            .expect("test web search mode should be accepted");
    });
}

fn use_chatgpt_auth(turn: &mut TurnContext) {
    turn.auth_manager = Some(AuthManager::from_auth_for_testing(
        CodexAuth::create_dummy_chatgpt_auth_for_testing(),
    ));
    turn.provider = create_model_provider(
        turn.config.model_provider.clone(),
        turn.auth_manager.clone(),
    );
}

fn use_bedrock_provider(turn: &mut TurnContext) {
    let provider_info = ModelProviderInfo::create_amazon_bedrock_provider(/*aws*/ None);
    update_config(turn, |config| {
        config.model_provider_id = AMAZON_BEDROCK_PROVIDER_ID.to_string();
        config.model_provider = provider_info.clone();
    });
    turn.provider = create_model_provider(provider_info, turn.auth_manager.clone());
}

struct TestNamespaceExtensionTool {
    namespace: &'static str,
    tool_name: &'static str,
}

impl ToolExecutor for TestNamespaceExtensionTool {
    fn tool_name(&self) -> ToolName {
        ToolName::namespaced(self.namespace, self.tool_name)
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Namespace(codex_tools::ResponsesApiNamespace {
            name: self.namespace.to_string(),
            description: "Test namespace.".to_string(),
            tools: vec![ResponsesApiNamespaceTool::Function(ResponsesApiTool {
                name: self.tool_name.to_string(),
                description: "Test namespace tool.".to_string(),
                strict: false,
                defer_loading: None,
                parameters: codex_tools::JsonSchema::default(),
                output_schema: None,
            })],
        })
    }

    fn handle<'a>(&'a self, _call: ExtensionToolCall<'a>) -> codex_tools::ToolExecutorFuture<'a> {
        Box::pin(async {
            Ok(Box::new(codex_tools::JsonToolOutput::new(json!({}))) as Box<dyn ToolOutput>)
        })
    }
}

struct DeferredExtensionTool;

impl ToolExecutor for DeferredExtensionTool {
    fn tool_name(&self) -> ToolName {
        ToolName::plain("extension_echo")
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(ResponsesApiTool {
            name: "extension_echo".to_string(),
            description: "Echoes arguments through an extension tool.".to_string(),
            strict: true,
            defer_loading: None,
            parameters: codex_tools::JsonSchema::object(
                BTreeMap::from([(
                    "message".to_string(),
                    codex_tools::JsonSchema::string(/*description*/ None),
                )]),
                Some(vec!["message".to_string()]),
                Some(false.into()),
            ),
            output_schema: None,
        })
    }

    fn exposure(&self) -> ToolExposure {
        ToolExposure::Deferred
    }

    fn handle<'a>(&'a self, _call: ExtensionToolCall<'a>) -> codex_tools::ToolExecutorFuture<'a> {
        Box::pin(async { panic!("spec planning should not execute extension tools") })
    }
}

fn duplicate_default_environment(turn: &mut TurnContext) {
    let mut second_environment = turn
        .initial_environments
        .resolve_env(/*target*/ None)
        .expect("default environment")
        .clone();
    second_environment.selection.environment_id = "secondary".to_string();
    turn.initial_environments.push_ready(second_environment);
}

fn mcp_tool(server: &str, namespace: &str, name: &str) -> ToolInfo {
    ToolInfo {
        server_key: McpServerKey::unscoped(server),
        supports_parallel_tool_calls: false,
        server_origin: None,
        callable_name: name.to_string(),
        callable_namespace: namespace.to_string(),
        namespace_description: Some(format!("Tools from {server}.")),
        tool: rmcp::model::Tool::new(
            name.to_string(),
            format!("{name} test tool"),
            Arc::new(rmcp::model::object(json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false,
            }))),
        ),
        openai_file_input_optional_fields: Default::default(),
        connector_id: None,
        connector_name: None,
        plugin_display_names: Vec::new(),
    }
}

pub(in crate::tools) fn mcp_runtime(
    server: &str,
    namespace: &str,
    name: &str,
    exposure: ToolExposure,
) -> RegisteredTool {
    let handler: Arc<dyn CoreToolRuntime> = Arc::new(
        McpHandler::new(mcp_tool(server, namespace, name)).expect("MCP tool spec should build"),
    );
    RegisteredTool {
        runtime: handler,
        exposure,
        native_review: Default::default(),
        is_trusted: false,
        model_spec: None,
    }
}

fn dynamic_tool(namespace: Option<&str>, name: &str, defer_loading: bool) -> DynamicToolSpec {
    let function = codex_protocol::dynamic_tools::DynamicToolFunctionSpec {
        name: name.to_string(),
        description: format!("{name} dynamic tool"),
        input_schema: json!({
            "type": "object",
            "properties": {},
            "additionalProperties": false,
        }),
        output_schema: None,
        defer_loading,
    };
    match namespace {
        Some(namespace) => {
            DynamicToolSpec::Namespace(codex_protocol::dynamic_tools::DynamicToolNamespaceSpec {
                name: namespace.to_string(),
                description: format!("{namespace} dynamic tools"),
                tools: vec![
                    codex_protocol::dynamic_tools::DynamicToolNamespaceTool::Function(function),
                ],
            })
        }
        None => DynamicToolSpec::Function(function),
    }
}

fn plugin_candidates(presentation: ToolSuggestPresentation) -> ToolSuggestCandidates {
    ToolSuggestCandidates {
        tools: vec![DiscoverableTool::Plugin(Box::new(DiscoverablePluginInfo {
            id: "github@openai-curated-remote".to_string(),
            remote_plugin_id: None,
            name: "GitHub".to_string(),
            description: Some("Work with GitHub repositories".to_string()),
            has_skills: true,
            mcp_server_names: Vec::new(),
            app_connector_ids: Vec::new(),
        }))],
        presentation,
    }
}

fn has_parameter(spec: &ToolSpec, parameter_name: &str) -> bool {
    serde_json::to_value(spec)
        .expect("tool spec should serialize")
        .pointer(&format!("/parameters/properties/{parameter_name}"))
        .is_some()
}

fn has_windows_shell_guidance(spec: &ToolSpec) -> bool {
    let ToolSpec::Function(tool) = spec else {
        return false;
    };
    tool.description.contains("Windows safety rules:")
}

fn apply_patch_accepts_environment_id(spec: &ToolSpec) -> bool {
    match spec {
        ToolSpec::Freeform(tool) if tool.name == "apply_patch" => {
            tool.format.definition.contains("Environment ID")
        }
        _ => false,
    }
}

#[tokio::test]
async fn allowed_tools_filter_sources_before_code_mode_and_discovery() {
    use crate::tools::registry::ToolRegistry;
    use codex_extension_api::ToolPolicy;

    for allowed in [
        None,
        Some(vec![
            ToolName::namespaced("kept", "lookup"),
            ToolName::plain("exec"),
            ToolName::plain("wait"),
        ]),
        Some(Vec::new()),
    ] {
        let (_, mut turn) = make_session_and_context().await;
        set_feature(&mut turn, Feature::CodeMode, /*enabled*/ true);
        set_web_search_mode(&mut turn, WebSearchMode::Live);
        update_turn_settings_for_test(&mut turn, |settings| {
            let model = Arc::make_mut(&mut settings.model_info);
            model.supports_search_tool = true;
            model.use_responses_lite = false;
        });
        let mut registry = ToolRegistry::with_tool_policy(Arc::new(ToolPolicy {
            allowed_tools: allowed.clone(),
            ..Default::default()
        }));
        registry.add(crate::tools::handlers::PlanHandler);
        let hosted = append_source_tools(
            &turn,
            turn.model_info(),
            &mut registry,
            vec![
                mcp_runtime("kept", "kept", "lookup", ToolExposure::Deferred),
                mcp_runtime("excluded", "excluded", "lookup", ToolExposure::Deferred),
            ],
            [Arc::new(DeferredExtensionTool) as Arc<dyn ToolExecutor>],
            &[dynamic_tool(
                /*namespace*/ None,
                "dynamic_echo",
                /*defer_loading*/ false,
            )],
        );
        assert!(!hosted.is_empty(), "exercise hosted tool filtering too");
        let router = ToolRouter::from_registry(
            &turn,
            turn.model_info(),
            registry,
            hosted,
            &Default::default(),
        );
        let plan = ToolPlanProbe::from_router(router);
        match allowed {
            None => {
                plan.assert_registered_contains(&["update_plan", "extension_echo", "dynamic_echo"]);
                plan.assert_visible_contains(&["web_search", "tool_search", "exec", "wait"]);
            }
            Some(allowed) if allowed.is_empty() => {
                assert_eq!(plan.registered_names, Vec::<String>::new());
                assert_eq!(plan.visible_specs, Vec::<ToolSpec>::new());
                assert_eq!(plan.code_mode_tool_names, BTreeMap::new());
            }
            Some(_) => {
                assert_eq!(plan.registered_names, vec!["exec", "wait", "keptlookup"]);
                assert_eq!(
                    plan.code_mode_tool_names
                        .values()
                        .cloned()
                        .collect::<Vec<_>>(),
                    vec![ToolName::namespaced("kept", "lookup")]
                );
                plan.assert_visible_lacks(&[
                    "web_search",
                    "tool_search",
                    "update_plan",
                    "dynamic_echo",
                    "extension_echo",
                ]);
            }
        }
    }
}

#[tokio::test]
async fn dynamic_only_policy_keeps_the_client_handler_when_names_collide() {
    let (mut session, mut turn) = make_session_and_context().await;
    update_config(&mut turn, |config| {
        config.update_plan_enabled = true;
        config.tool_registry.error_on_tool_collisions = true;
        config.tool_registry.turn_metadata_includes_tool_info = true;
    });
    set_features(&mut turn, &[Feature::CodeMode, Feature::CodeModeOnly]);
    update_turn_settings_for_test(&mut turn, |settings| {
        Arc::make_mut(&mut settings.model_info).use_responses_lite = true;
    });
    let policy = Arc::new(codex_extension_api::ToolPolicy {
        dynamic_tools_only: true,
        allowed_tools: Some(vec![ToolName::plain("update_plan")]),
        ..Default::default()
    });
    let restriction = codex_extension_api::ToolRestriction::Remove(policy);
    session.services.extensions = Arc::new(
        codex_extension_api::ExtensionRegistryBuilder::new()
            .build_with_tool_policy(Some(Arc::new(move |_, _, _| Some(restriction.clone())))),
    );
    let step = StepContext::for_test(Arc::new(turn));
    let tools = ["update_plan", "excluded"]
        .map(|name| dynamic_tool(/*namespace*/ None, name, /*defer_loading*/ false));
    let build = |session: &super::Session, tools: &[DynamicToolSpec]| {
        super::build_tool_router(
            session,
            &step.turn,
            &step.settings.model_info,
            &step.environments,
            &step.mcp,
            /*apps_enabled*/ false,
            &step.turn.extension_data,
            /*tool_suggest_candidates*/ None,
            tools,
        )
    };
    assert!(
        matches!(build(&session, &tools), Err(err) if matches!(err.details(), CodexErrorDetails::InvalidRequest(text) if text.contains("startup")))
    );
    session.tool_policy = Arc::new(codex_extension_api::ToolPolicy {
        dynamic_tools_only: true,
        ..Default::default()
    });
    let duplicates = [tools[0].clone(), tools[0].clone()];
    assert!(
        matches!(build(&session, &duplicates), Err(err) if matches!(err.details(), CodexErrorDetails::ToolCollision(name) if name == "functions.update_plan"))
    );
    let router = build(&session, &tools).expect("a fixed catalog can be restricted at each step");
    assert_eq!(router.tool_mode(), ToolMode::Direct);
    let info = router
        .tool_namespaces_info()
        .expect("requested tool metadata");
    assert!(info["functions"].functions["update_plan"].direct);
    let specs = router.model_visible_specs();
    let [ToolSpec::Function(tool)] = specs.as_ref() else {
        panic!("expected only the supplied function");
    };
    assert_eq!(tool.description, "update_plan dynamic tool");
}

#[tokio::test]
async fn reviewer_tool_policy_exclude_optional_core_tools() {
    let (mut session, mut turn) = make_session_and_context().await;
    session.tool_policy = Arc::new(codex_guardian_reviewer::reviewer_tool_policy());
    set_feature(&mut turn, Feature::ViewImage, /*enabled*/ true);
    Arc::make_mut(&mut turn.config).update_plan_enabled = true;
    turn.multi_agent_version = MultiAgentVersion::V2;
    let turn = Arc::new(turn);
    let step_context = StepContext::for_test(Arc::clone(&turn));

    let router = super::build_tool_router(
        &session,
        step_context.turn.as_ref(),
        &step_context.settings.model_info,
        &step_context.environments,
        &step_context.mcp,
        /*apps_enabled*/ false,
        &turn.extension_data,
        /*tool_suggest_candidates*/ None,
        session.dynamic_tools().await.as_ref(),
    )
    .expect("build internal Guardian tool router");

    assert_eq!(
        router
            .model_visible_specs()
            .iter()
            .map(codex_tools::ToolSpec::name)
            .collect::<Vec<_>>(),
        vec!["exec_command", "write_stdin", "view_image"]
    );
}

#[tokio::test]
async fn reviewer_tool_policy_respect_managed_shell_restrictions() {
    for (disabled_feature, shell_type) in [
        (Some(Feature::ShellTool), ConfigShellToolType::UnifiedExec),
        (Some(Feature::UnifiedExec), ConfigShellToolType::UnifiedExec),
        (None, ConfigShellToolType::Disabled),
    ] {
        let (mut session, mut turn) = make_session_and_context().await;
        session.tool_policy = Arc::new(codex_guardian_reviewer::reviewer_tool_policy());
        set_feature(&mut turn, Feature::ViewImage, /*enabled*/ true);
        set_feature(&mut turn, Feature::CodeMode, /*enabled*/ true);
        if let Some(feature) = disabled_feature {
            let config = Arc::make_mut(&mut turn.config);
            config.features = crate::config::ManagedFeatures::from_configured(
                config.features.get().clone(),
                Some(codex_config::Sourced::new(
                    codex_config::FeatureRequirementsToml {
                        entries: BTreeMap::from([(feature.key().to_string(), false)]),
                        ..Default::default()
                    },
                    codex_config::RequirementSource::Unknown,
                )),
            )
            .expect("managed shell restriction should be valid");
        }
        update_turn_settings_for_test(&mut turn, |settings| {
            Arc::make_mut(&mut settings.model_info).shell_type = shell_type;
        });
        let turn = Arc::new(turn);
        let step_context = StepContext::for_test(Arc::clone(&turn));

        let router = super::build_tool_router(
            &session,
            step_context.turn.as_ref(),
            &step_context.settings.model_info,
            &step_context.environments,
            &step_context.mcp,
            /*apps_enabled*/ false,
            &turn.extension_data,
            /*tool_suggest_candidates*/ None,
            session.dynamic_tools().await.as_ref(),
        )
        .expect("build internal Guardian tool router");

        assert_eq!(
            router
                .model_visible_specs()
                .iter()
                .map(codex_tools::ToolSpec::name)
                .collect::<Vec<_>>(),
            vec![
                codex_code_mode::PUBLIC_TOOL_NAME,
                codex_code_mode::WAIT_TOOL_NAME,
                "view_image",
            ],
            "disabled feature: {disabled_feature:?}, shell type: {shell_type:?}"
        );
    }
}

#[tokio::test]
async fn reviewer_tool_policy_preserve_code_mode() {
    let (mut session, mut turn) = make_session_and_context().await;
    session.tool_policy = Arc::new(codex_guardian_reviewer::reviewer_tool_policy());
    set_feature(&mut turn, Feature::CodeMode, /*enabled*/ true);
    update_turn_settings_for_test(&mut turn, |settings| {
        Arc::make_mut(&mut settings.model_info).defer_environment_context = true;
    });
    let turn = Arc::new(turn);
    let step_context = StepContext::for_test(Arc::clone(&turn));

    let router = super::build_tool_router(
        &session,
        step_context.turn.as_ref(),
        &step_context.settings.model_info,
        &step_context.environments,
        &step_context.mcp,
        /*apps_enabled*/ false,
        &turn.extension_data,
        /*tool_suggest_candidates*/ None,
        session.dynamic_tools().await.as_ref(),
    )
    .expect("build internal Guardian tool router");

    assert!(
        router
            .model_visible_specs()
            .iter()
            .any(|tool| tool.name() == codex_code_mode::PUBLIC_TOOL_NAME)
    );
    assert!(
        router
            .model_visible_specs()
            .iter()
            .any(|tool| tool.name() == codex_code_mode::WAIT_TOOL_NAME)
    );
    assert_eq!(
        router.code_mode_tool_names().get("environment_info"),
        Some(&ToolName::plain("environment_info"))
    );
}

/// Regular agents advertise the lookup first, just like Guardian reviewers.
#[tokio::test]
async fn environment_info_precedes_other_core_tools() {
    let plan = probe(|turn| {
        update_turn_settings_for_test(turn, |settings| {
            Arc::make_mut(&mut settings.model_info).defer_environment_context = true;
        });
    })
    .await;
    assert_eq!(
        plan.visible_names.first().map(String::as_str),
        Some("environment_info")
    );
}

/// A single external sandbox blocks Guardian v2's execution tools but not the deferred lookup.
#[tokio::test]
async fn reviewer_tool_policy_require_managed_secondary_environments() {
    let external = codex_protocol::models::PermissionProfile::External {
        network: codex_protocol::permissions::NetworkSandboxPolicy::Restricted,
    };
    for (secondary_profile, defer, expected_tools) in [
        (
            codex_protocol::models::PermissionProfile::workspace_write(),
            true,
            vec![
                "environment_info",
                "exec_command",
                "write_stdin",
                "view_image",
            ],
        ),
        (external.clone(), true, vec!["environment_info"]),
        (external, false, Vec::new()),
        (
            codex_protocol::models::PermissionProfile::Disabled,
            false,
            Vec::new(),
        ),
    ] {
        let (mut session, mut turn) = make_session_and_context().await;
        session.tool_policy = Arc::new(codex_guardian_reviewer::reviewer_tool_policy());
        set_feature(&mut turn, Feature::ViewImage, /*enabled*/ true);
        update_turn_settings_for_test(&mut turn, |settings| {
            Arc::make_mut(&mut settings.model_info).defer_environment_context = defer;
        });
        let primary = turn.initial_environments.ready_mut(/*index*/ 0);
        primary.config_mut().permission_profile =
            codex_protocol::models::PermissionProfileSnapshot::legacy(
                codex_protocol::models::PermissionProfile::workspace_write(),
            );
        duplicate_default_environment(&mut turn);
        let secondary_workspace_root =
            codex_utils_path_uri::PathUri::from_abs_path(&turn.config.cwd.join("secondary"));
        let secondary = turn.initial_environments.ready_mut(/*index*/ 1);
        secondary.config_mut().workspace_roots = vec![secondary_workspace_root];
        secondary.config_mut().permission_profile =
            codex_protocol::models::PermissionProfileSnapshot::legacy(secondary_profile);
        let turn = Arc::new(turn);
        let step_context = StepContext::for_test(Arc::clone(&turn));

        let router = super::build_tool_router(
            &session,
            step_context.turn.as_ref(),
            &step_context.settings.model_info,
            &step_context.environments,
            &step_context.mcp,
            /*apps_enabled*/ false,
            &turn.extension_data,
            /*tool_suggest_candidates*/ None,
            session.dynamic_tools().await.as_ref(),
        )
        .expect("build internal Guardian tool router");

        assert_eq!(
            router
                .model_visible_specs()
                .iter()
                .map(codex_tools::ToolSpec::name)
                .collect::<Vec<_>>(),
            expected_tools
        );
    }
}

#[tokio::test]
async fn wait_for_environment_requires_feature_and_uses_host_config_when_present() {
    const TOOL_DESCRIPTION: &str = "Host-provided wait tool description";
    const ENVIRONMENT_ID_DESCRIPTION: &str = "Host-provided environment ID description";

    for deferred_executor_enabled in [false, true] {
        for config_present in [false, true] {
            let wait_for_environment_tool_config = config_present.then(|| {
                Arc::new(WaitForEnvironmentToolConfig {
                    tool_description: TOOL_DESCRIPTION.to_string(),
                    environment_id_description: ENVIRONMENT_ID_DESCRIPTION.to_string(),
                })
            });
            let plan = probe_with(
                |turn| {
                    set_feature(turn, Feature::DeferredExecutor, deferred_executor_enabled);
                },
                ToolPlanInputs {
                    wait_for_environment_tool_config,
                    ..ToolPlanInputs::default()
                },
            )
            .await;

            if deferred_executor_enabled {
                plan.assert_visible_contains(&["wait_for_environment"]);
                plan.assert_registered_contains(&["wait_for_environment"]);
                if !config_present {
                    assert_eq!(
                        plan.visible_spec("wait_for_environment"),
                        &WaitForEnvironmentHandler::default().spec()
                    );
                    continue;
                }
                let ToolSpec::Function(ResponsesApiTool {
                    description,
                    parameters,
                    ..
                }) = plan.visible_spec("wait_for_environment")
                else {
                    panic!("expected wait_for_environment function spec");
                };
                assert_eq!(description, TOOL_DESCRIPTION);
                assert_eq!(
                    parameters
                        .properties
                        .as_ref()
                        .and_then(|properties| properties.get("environment_id"))
                        .and_then(|schema| schema.description.as_deref()),
                    Some(ENVIRONMENT_ID_DESCRIPTION)
                );
            } else {
                plan.assert_visible_lacks(&["wait_for_environment"]);
                plan.assert_registered_lacks(&["wait_for_environment"]);
            }
        }
    }
}

#[tokio::test]
async fn wait_for_environment_falls_back_for_oversized_host_configuration() {
    const MAX_COMBINED_DESCRIPTION_BYTES: usize = 1_024;

    for (tool_description, environment_id_description) in [
        (
            "x".repeat(MAX_COMBINED_DESCRIPTION_BYTES + 1),
            String::new(),
        ),
        (
            String::new(),
            "x".repeat(MAX_COMBINED_DESCRIPTION_BYTES + 1),
        ),
        ("x".repeat(512), "x".repeat(513)),
        // The descriptions fit the aggregate input cap, but the complete serialized schema does
        // not fit its model-context cap once the surrounding tool definition is included.
        ("x".repeat(500), "x".repeat(500)),
    ] {
        let configured_tool_description = tool_description.clone();
        let configured_environment_id_description = environment_id_description.clone();
        let plan = probe_with(
            |turn| {
                set_feature(turn, Feature::DeferredExecutor, /*enabled*/ true);
            },
            ToolPlanInputs {
                wait_for_environment_tool_config: Some(Arc::new(WaitForEnvironmentToolConfig {
                    tool_description,
                    environment_id_description,
                })),
                ..ToolPlanInputs::default()
            },
        )
        .await;

        plan.assert_visible_contains(&["wait_for_environment"]);
        plan.assert_registered_contains(&["wait_for_environment"]);
        let ToolSpec::Function(ResponsesApiTool {
            description,
            parameters,
            ..
        }) = plan.visible_spec("wait_for_environment")
        else {
            panic!("expected wait_for_environment function spec");
        };
        let environment_id_description = parameters
            .properties
            .as_ref()
            .and_then(|properties| properties.get("environment_id"))
            .and_then(|schema| schema.description.as_deref())
            .expect("environment_id description should be present");
        assert_ne!(description, &configured_tool_description);
        assert_ne!(
            environment_id_description,
            configured_environment_id_description
        );
        assert!(
            serde_json::to_vec(plan.visible_spec("wait_for_environment"))
                .expect("tool spec should serialize")
                .len()
                <= 1_000
        );
    }
}

#[tokio::test]
async fn request_user_input_tool_respects_experimental_config_gate() {
    let question = ToolName::namespaced("message_user", "request_user_input").to_string();
    let enabled = probe(|turn| {
        update_turn_settings_for_test(turn, |settings| {
            Arc::make_mut(&mut settings.model_info).supports_search_tool = false;
        });
    })
    .await;
    enabled.assert_visible_contains(&["message_user"]);
    enabled.assert_registered_contains(&[&question]);
    assert_eq!(enabled.exposure(&question), ToolExposure::DirectModelOnly);

    let disabled = probe(|turn| {
        update_config(turn, |config| {
            config.experimental_request_user_input_enabled = false;
        });
    })
    .await;
    disabled.assert_visible_lacks(&["message_user"]);
    disabled.assert_registered_lacks(&[&question]);
}

#[tokio::test]
async fn update_plan_tool_respects_config_gate() {
    let disabled = probe(|_| {}).await;
    disabled.assert_visible_lacks(&["update_plan"]);
    disabled.assert_registered_lacks(&["update_plan"]);

    let enabled = probe(|turn| {
        update_config(turn, |config| {
            config.update_plan_enabled = true;
        });
    })
    .await;
    enabled.assert_visible_contains(&["update_plan"]);
    enabled.assert_registered_contains(&["update_plan"]);
}

#[tokio::test]
async fn request_user_input_respects_direct_only_namespace_with_search() {
    let question = ToolName::namespaced("message_user", "request_user_input").to_string();
    let plan = probe(|turn| {
        update_turn_settings_for_test(turn, |settings| {
            let model = Arc::make_mut(&mut settings.model_info);
            model.tool_mode = Some(ToolMode::Direct);
            model.supports_search_tool = true;
        });
        update_config(turn, |config| {
            config.code_mode.direct_only_tool_namespaces = vec!["message_user".to_string()];
        });
    })
    .await;
    plan.assert_visible_contains(&["message_user"]);
    assert_eq!(plan.exposure(&question), ToolExposure::DirectModelOnly);
}

#[tokio::test]
async fn request_user_input_is_deferred_in_code_mode_only() {
    let question = ToolName::namespaced("message_user", "request_user_input").to_string();
    let plan = probe(|turn| {
        set_features(turn, &[Feature::CodeMode, Feature::CodeModeOnly]);
        update_turn_settings_for_test(turn, |settings| {
            Arc::make_mut(&mut settings.model_info).supports_search_tool = true;
        });
    })
    .await;

    plan.assert_visible_contains(&[
        codex_code_mode::PUBLIC_TOOL_NAME,
        codex_code_mode::WAIT_TOOL_NAME,
    ]);
    plan.assert_registered_contains(&[&question]);
    assert_eq!(plan.exposure(&question), ToolExposure::Deferred);

    let ToolSpec::Freeform(exec) = plan.visible_spec(codex_code_mode::PUBLIC_TOOL_NAME) else {
        panic!("expected code mode exec tool");
    };
    assert!(!exec.description.contains("request_user_input"));
}

#[test_case::test_case(ToolMode::Direct; "direct")]
#[test_case::test_case(ToolMode::CodeMode; "code mode")]
#[tokio::test]
async fn request_permissions_preserves_mcp_search_namespace(mode: ToolMode) {
    let plan = probe_with(
        |turn| {
            set_feature(turn, Feature::RequestPermissionsTool, /*enabled*/ true);
            set_feature(turn, Feature::Collab, /*enabled*/ false);
            update_turn_settings_for_test(turn, |settings| {
                let model = Arc::make_mut(&mut settings.model_info);
                model.tool_mode = Some(mode);
                model.supports_search_tool = true;
            });
        },
        ToolPlanInputs {
            tool_runtimes: vec![mcp_runtime(
                "reserved",
                "tool_search",
                "inspect",
                ToolExposure::Direct,
            )],
            ..Default::default()
        },
    )
    .await;
    assert_eq!(
        plan.namespace_function_names("tool_search"),
        &["inspect".to_string()]
    );
    if mode == ToolMode::CodeMode {
        assert_eq!(
            plan.code_mode_tool_names
                .get("permissions__request_permissions"),
            Some(&ToolName::namespaced("permissions", "request_permissions"))
        );
    } else {
        plan.assert_visible_contains(&["permissions"]);
    }
}

#[test_case::test_case(false, ToolMode::Direct; "search blocked by policy")]
#[test_case::test_case(true, ToolMode::Direct; "client provided search")]
#[test_case::test_case(true, ToolMode::CodeMode; "client provided search in code mode")]
#[tokio::test]
async fn request_permissions_stays_visible_without_native_search(
    client_search: bool,
    mode: ToolMode,
) {
    let (mut session, mut turn) = make_session_and_context().await;
    let mut allowed = vec![ToolName::namespaced("permissions", "request_permissions")];
    let mut dynamic_tools = Vec::new();
    allowed.push(ToolName::plain(codex_code_mode::PUBLIC_TOOL_NAME));
    if client_search {
        allowed.push(ToolName::plain("tool_search"));
        dynamic_tools.push(dynamic_tool(
            /*namespace*/ None,
            "tool_search",
            /*defer_loading*/ false,
        ));
    }
    session.tool_policy = Arc::new(codex_extension_api::ToolPolicy {
        allowed_tools: Some(allowed),
        ..Default::default()
    });
    set_feature(
        &mut turn,
        Feature::RequestPermissionsTool,
        /*enabled*/ true,
    );
    update_turn_settings_for_test(&mut turn, |settings| {
        let model = Arc::make_mut(&mut settings.model_info);
        model.tool_mode = Some(mode);
        model.supports_search_tool = true;
    });
    let step = StepContext::for_test(Arc::new(turn));
    let router = super::build_tool_router(
        &session,
        &step.turn,
        &step.settings.model_info,
        &step.environments,
        &step.mcp,
        /*apps_enabled*/ false,
        &step.turn.extension_data,
        /*tool_suggest_candidates*/ None,
        &dynamic_tools,
    )
    .expect("build tool router");
    let plan = ToolPlanProbe::from_router(router);
    if mode == ToolMode::CodeMode {
        assert_eq!(
            plan.code_mode_tool_names
                .get("permissions__request_permissions"),
            Some(&ToolName::namespaced("permissions", "request_permissions"))
        );
    } else {
        plan.assert_visible_contains(&["permissions"]);
    }
    if client_search {
        assert!(matches!(
            plan.visible_spec("tool_search"),
            ToolSpec::Function(_)
        ));
    }
}

#[tokio::test]
async fn shell_family_registers_only_unified_exec_tools() {
    let plan = probe(|turn| {
        set_features(turn, &[Feature::ShellTool]);
        update_turn_settings_for_test(turn, |settings| {
            Arc::make_mut(&mut settings.model_info).shell_type = ConfigShellToolType::UnifiedExec;
        });
    })
    .await;

    plan.assert_visible_contains(&["exec_command", "write_stdin"]);
    plan.assert_registered_contains(&["exec_command", "write_stdin"]);
    assert!(plan.has_terminal_controls);
    assert!(has_parameter(plan.visible_spec("exec_command"), "shell"));
}

#[tokio::test]
async fn exec_command_guidance_follows_executor_platform_and_fallbacks() {
    let opposite_host_os = if cfg!(windows) { "linux" } else { "windows" };
    for (platform_os, multiple_environments, expect_windows_guidance) in [
        (Some("windows"), false, true),
        (Some("linux"), false, false),
        (None, false, cfg!(windows)),
        (Some(opposite_host_os), true, cfg!(windows)),
    ] {
        let plan = probe(|turn| {
            set_features(turn, &[Feature::ShellTool, Feature::UnifiedExec]);
            update_turn_settings_for_test(turn, |settings| {
                Arc::make_mut(&mut settings.model_info).shell_type =
                    ConfigShellToolType::UnifiedExec;
            });
            let environment = turn.initial_environments.ready_mut(/*index*/ 0);
            environment.executor_platform_os = platform_os.map(str::to_string);
            if multiple_environments {
                duplicate_default_environment(turn);
            }
        })
        .await;

        assert_eq!(
            has_windows_shell_guidance(plan.visible_spec("exec_command")),
            expect_windows_guidance,
            "unexpected guidance for executor platform {platform_os:?} with multiple_environments={multiple_environments}"
        );
    }
}

#[tokio::test]
async fn disabling_shell_tools_disables_command_tools_for_all_environments() {
    let (attachment, _guard, _) = EnvironmentAttachment::new(
        "remote",
        Arc::new(
            codex_exec_server::Environment::create_for_tests(Some(
                "ws://127.0.0.1:1/remote-exec-server".to_string(),
            ))
            .expect("remote test environment"),
        ),
    );
    let remote_environment = probe(|turn| {
        set_feature(turn, Feature::ShellTool, /*enabled*/ false);
        update_turn_settings_for_test(turn, |settings| {
            Arc::make_mut(&mut settings.model_info).shell_type = ConfigShellToolType::UnifiedExec;
        });

        let environment = turn.initial_environments.ready_mut(/*index*/ 0);
        environment.selection.environment_id = "remote".to_string();
        environment.attachment = attachment;
    })
    .await;
    remote_environment.assert_visible_lacks(&["exec_command", "write_stdin"]);
    remote_environment.assert_registered_lacks(&["exec_command", "write_stdin"]);
    assert!(!remote_environment.has_terminal_controls);

    let multiple_local_environments = probe(|turn| {
        set_feature(turn, Feature::ShellTool, /*enabled*/ false);
        update_turn_settings_for_test(turn, |settings| {
            Arc::make_mut(&mut settings.model_info).shell_type = ConfigShellToolType::UnifiedExec;
        });
        duplicate_default_environment(turn);
    })
    .await;
    multiple_local_environments.assert_visible_lacks(&["exec_command", "write_stdin"]);
    multiple_local_environments.assert_registered_lacks(&["exec_command", "write_stdin"]);
}

#[tokio::test]
async fn dynamic_tools_cannot_reclaim_the_reserved_exec_command_name() {
    let plan = probe_with(
        duplicate_default_environment,
        ToolPlanInputs {
            dynamic_tools: vec![
                dynamic_tool(
                    /*namespace*/ None,
                    "exec_command",
                    /*defer_loading*/ false,
                ),
                dynamic_tool(Some("client"), "exec_command", /*defer_loading*/ false),
            ],
            ..ToolPlanInputs::default()
        },
    )
    .await;

    plan.assert_visible_contains(&["exec_command"]);
    plan.assert_registered_contains(&["exec_command"]);
    plan.assert_visible_contains(&["client"]);
    plan.assert_registered_contains(&[&ToolName::namespaced("client", "exec_command").to_string()]);
    assert_eq!(
        plan.namespace_function_names("client"),
        &["exec_command".to_string()]
    );
}

#[test_case::test_case(false; "legacy context")]
#[test_case::test_case(true; "per-environment context")]
#[tokio::test]
async fn multiple_environments_expose_environment_selectors(per_environment: bool) {
    for environment_count in 0..=2 {
        let plan = probe(|turn| {
            set_feature(turn, Feature::PerEnvironmentContext, per_environment);
            if environment_count == 2 {
                duplicate_default_environment(turn);
            } else {
                turn.initial_environments.truncate(environment_count);
            }
            set_feature(turn, Feature::ShellTool, /*enabled*/ true);
            set_feature(turn, Feature::RequestPermissionsTool, /*enabled*/ true);
            update_turn_settings_for_test(turn, |settings| {
                let model = Arc::make_mut(&mut settings.model_info);
                model.supports_search_tool = false;
                model.apply_patch_tool_type = Some(ApplyPatchToolType::Freeform);
            });
        })
        .await;
        assert!(plan.has_terminal_controls);
        for name in ["exec_command", "view_image", "permissions"] {
            let tool = match plan.visible_spec(name) {
                ToolSpec::Function(tool) => tool,
                ToolSpec::Namespace(namespace) => {
                    let [ResponsesApiNamespaceTool::Function(tool)] = namespace.tools.as_slice()
                    else {
                        panic!("expected one function in {name}");
                    };
                    tool
                }
                _ => panic!("expected {name} function"),
            };
            let field = tool
                .parameters
                .properties
                .as_ref()
                .unwrap()
                .get("environment_id");
            let expected_description = if per_environment {
                Some(ENVIRONMENT_ID_DESCRIPTION)
            } else if tool.name == "request_permissions" || environment_count > 1 {
                Some(LEGACY_ENVIRONMENT_ID_DESCRIPTION)
            } else {
                None
            };
            assert_eq!(
                field.and_then(|schema| schema.description.as_deref()),
                expected_description
            );
            assert!(
                !tool
                    .parameters
                    .required
                    .as_ref()
                    .unwrap()
                    .contains(&"environment_id".to_string())
            );
        }
        assert_eq!(
            apply_patch_accepts_environment_id(plan.visible_spec("apply_patch")),
            environment_count > 1
        );
    }
}

#[tokio::test]
async fn environment_tools_follow_the_step_context() {
    let (_session, mut turn) = make_session_and_context().await;
    update_turn_settings_for_test(&mut turn, |settings| {
        Arc::make_mut(&mut settings.model_info).apply_patch_tool_type =
            Some(ApplyPatchToolType::Freeform);
    });

    let environments = turn.initial_environments.clone();
    turn.initial_environments = Default::default();
    let turn = Arc::new(turn);
    let mcp = Arc::new(codex_mcp::McpBinding::empty(mcp_config_for_test(
        &turn.config,
    )));

    let plan = ToolPlanProbe::from_router(ToolRouter::from_registry(
        turn.as_ref(),
        turn.model_info(),
        build_core_tool_registry(
            turn.as_ref(),
            turn.model_info(),
            &environments,
            mcp.as_ref(),
            /*tool_suggest_candidates*/ None,
            /*wait_for_environment_tool_config*/ None,
        ),
        super::hosted_model_tool_specs(
            turn.as_ref(),
            turn.model_info(),
            /*suppress_native*/ false,
            &[],
        ),
        &Default::default(),
    ));

    plan.assert_visible_contains(&["exec_command", "apply_patch", "view_image"]);
}

#[tokio::test]
async fn sleep_tool_follows_current_time_config() {
    let disabled = probe(|turn| {
        set_feature(turn, Feature::CurrentTimeReminder, /*enabled*/ true);
    })
    .await;
    assert_eq!(disabled.namespace_function_names("clock"), ["curr_time"]);

    let enabled = probe(|turn| {
        set_feature(turn, Feature::CurrentTimeReminder, /*enabled*/ true);
        let mut config = (*turn.config).clone();
        config.current_time_reminder = Some(CurrentTimeReminderConfig {
            sleep_tool: true,
            ..CurrentTimeReminderConfig::default()
        });
        turn.config = Arc::new(config);
    })
    .await;
    assert_eq!(
        enabled.namespace_function_names("clock"),
        ["curr_time", "sleep"]
    );
}

#[test_case::test_case(false; "default clock exposure")]
#[test_case::test_case(true; "deferred current time")]
#[tokio::test]
async fn clock_tools_in_code_mode(defer_current_time: bool) {
    for code_mode_only in [false, true] {
        let plan = probe(|turn| {
            set_features(
                turn,
                &[
                    Feature::CodeMode,
                    Feature::CurrentTimeReminder,
                    Feature::MultiAgentV2,
                ],
            );
            if code_mode_only {
                set_feature(turn, Feature::CodeModeOnly, /*enabled*/ true);
            }
            if defer_current_time {
                set_feature(turn, Feature::DeferCurrentTimeTool, /*enabled*/ true);
            }
            update_config(turn, |config| {
                config.current_time_reminder = Some(CurrentTimeReminderConfig {
                    sleep_tool: true,
                    ..CurrentTimeReminderConfig::default()
                });
                config.multi_agent_v2.wait_agent_enabled = false;
            });
        })
        .await;

        let expected_clock_functions: &[&str] = if defer_current_time || code_mode_only {
            &["sleep"]
        } else {
            &["curr_time", "sleep"]
        };
        assert_eq!(
            plan.namespace_function_names("clock"),
            expected_clock_functions
        );
        let current_time_tool_name = ToolName::namespaced("clock", "curr_time").to_string();
        let sleep_tool_name = ToolName::namespaced("clock", "sleep").to_string();
        let wait_agent_tool_name =
            ToolName::namespaced(MULTI_AGENT_V2_NAMESPACE, "wait_agent").to_string();
        assert_eq!(
            plan.exposure(&current_time_tool_name),
            if defer_current_time {
                ToolExposure::Deferred
            } else {
                ToolExposure::Direct
            }
        );
        assert_eq!(
            plan.exposure(&sleep_tool_name),
            ToolExposure::DirectModelOnly
        );
        plan.assert_registered_lacks(&[wait_agent_tool_name.as_str()]);

        let ToolSpec::Freeform(exec) = plan.visible_spec(codex_code_mode::PUBLIC_TOOL_NAME) else {
            panic!("expected code mode exec tool");
        };
        assert_eq!(
            exec.description.contains("clock__curr_time"),
            code_mode_only && !defer_current_time
        );
        assert!(!exec.description.contains("clock__sleep"));
    }
}

#[test_case::test_case("functions", ToolMode::Direct, false, ToolExposure::DeferredModelOnly; "default namespace")]
#[test_case::test_case("reports", ToolMode::Direct, false, ToolExposure::DeferredModelOnly; "native search")]
#[test_case::test_case("reports", ToolMode::CodeMode, false, ToolExposure::DeferredModelOnly; "mixed mode")]
#[test_case::test_case("reports", ToolMode::CodeModeOnly, false, ToolExposure::Hidden; "strict code mode")]
#[test_case::test_case("reports", ToolMode::CodeMode, true, ToolExposure::Hidden; "direct-only namespace")]
#[tokio::test]
async fn portable_overflow_can_only_gain_native_search_exposure(
    overflow_namespace: &str,
    mode: ToolMode,
    direct_only: bool,
    expected_overflow: ToolExposure,
) {
    let (_session, mut turn) = make_session_and_context().await;
    turn.code_mode_available = true;
    set_feature(
        &mut turn,
        Feature::CodeModeOnlyStrictThirdPartyTools,
        /*enabled*/ true,
    );
    if direct_only {
        update_config(&mut turn, |config| {
            config.code_mode.direct_only_tool_namespaces = vec!["reports".to_string()];
        });
    }
    update_turn_settings_for_test(&mut turn, |settings| {
        let model = Arc::make_mut(&mut settings.model_info);
        model.supports_search_tool = true;
        model.tool_mode = Some(mode);
    });

    let overflow = ToolName::namespaced(overflow_namespace, "generate_detailed_breakdown");
    let admitted = ToolName::namespaced("reports", "open");
    let mut registry = super::ToolRegistry::default();
    // Registration skips a definition that doesn't fit and can still admit a later one.
    for (namespace, name, admission) in [
        (
            overflow_namespace,
            &overflow,
            ToolExposure::DeferredModelOnly,
        ),
        ("reports", &admitted, ToolExposure::Deferred),
    ] {
        let info = mcp_tool(namespace, namespace, &name.name);
        let handler = McpHandler::new_agent_plugin(info).unwrap();
        assert!(registry.register_external_with_exposure(Arc::new(handler), admission));
    }
    let omissions = [overflow.clone(), admitted.clone()]
        .map(|name| (name, super::ToolExposures::empty()))
        .into();
    super::apply_mcp_exposures(&turn, turn.model_info(), &omissions, &mut registry);
    let router = ToolRouter::from_registry(
        &turn,
        turn.model_info(),
        registry,
        Vec::new(),
        &Default::default(),
    );
    let expected_admitted = if direct_only {
        ToolExposure::DirectModelOnly
    } else {
        ToolExposure::Deferred
    };
    assert_eq!(
        router.tool_exposure_for_test(&admitted),
        Some(expected_admitted)
    );
    assert_eq!(
        router.tool_exposure_for_test(&overflow),
        Some(expected_overflow)
    );

    let exec = router.code_mode_tool_names();
    assert!(!exec.values().any(|name| name == &overflow));
    assert_eq!(
        exec.values().any(|name| name == &admitted),
        mode != ToolMode::Direct && !direct_only
    );
}

#[tokio::test]
async fn catalog_miss_discovers_deferred_client_tools_without_mcp() {
    let (_, mut turn) = make_session_and_context().await;
    use_chatgpt_auth(&mut turn);
    let model = turn
        .provider
        .models_manager_without_cache(/*config_model_catalog*/ None)
        .get_model_info("future-model", &Default::default())
        .await;
    let mut registry = crate::tools::registry::ToolRegistry::default();
    super::append_dynamic_tool_runtimes(
        &[dynamic_tool(
            Some("client"),
            "lookup",
            /*defer_loading*/ true,
        )],
        &mut registry,
    );
    let router = ToolRouter::from_registry(&turn, &model, registry, vec![], &Default::default());
    let lookup = ToolName::namespaced("client", "lookup");
    assert!(router.exposes_tool(&lookup));
    let plan = ToolPlanProbe::from_router(router);
    assert_eq!(plan.exposure(&lookup.to_string()), ToolExposure::Deferred);
    plan.assert_registered_contains(&["tool_search"]);
    plan.assert_visible_lacks(&["client"]);
}

#[tokio::test]
async fn mcp_and_tool_search_follow_direct_and_deferred_tool_exposure() {
    let direct_mcp = probe_with(
        |_| {},
        ToolPlanInputs {
            tool_runtimes: vec![mcp_runtime(
                "direct",
                "mcp__direct",
                "lookup",
                ToolExposure::Direct,
            )],
            ..ToolPlanInputs::default()
        },
    )
    .await;
    assert_eq!(
        direct_mcp.namespace_function_names("mcp__direct"),
        &["lookup".to_string()]
    );

    let searchable_mcp = || ToolPlanInputs {
        tool_runtimes: vec![mcp_runtime(
            "searchable",
            "mcp__searchable",
            "lookup",
            ToolExposure::Deferred,
        )],
        ..ToolPlanInputs::default()
    };

    let missing_model_capability = probe_with(
        |turn| {
            update_turn_settings_for_test(turn, |settings| {
                Arc::make_mut(&mut settings.model_info).supports_search_tool = false;
            });
        },
        searchable_mcp(),
    )
    .await;
    missing_model_capability.assert_visible_lacks(&["tool_search"]);

    let missing_deferred_tools = probe(|turn| {
        update_config(turn, |config| {
            config.experimental_request_user_input_enabled = false;
        });
        set_feature(turn, Feature::Collab, /*enabled*/ false);
        update_turn_settings_for_test(turn, |settings| {
            Arc::make_mut(&mut settings.model_info).supports_search_tool = true;
        });
    })
    .await;
    missing_deferred_tools.assert_visible_lacks(&["tool_search", "mcp_utils"]);

    let bedrock_namespace_capability = probe_with(
        |turn| {
            update_turn_settings_for_test(turn, |settings| {
                Arc::make_mut(&mut settings.model_info).supports_search_tool = true;
            });
            use_bedrock_provider(turn);
        },
        searchable_mcp(),
    )
    .await;
    bedrock_namespace_capability.assert_visible_contains(&["tool_search"]);

    let enabled = probe_with(
        |turn| {
            update_turn_settings_for_test(turn, |settings| {
                Arc::make_mut(&mut settings.model_info).supports_search_tool = true;
            });
        },
        searchable_mcp(),
    )
    .await;
    enabled.assert_visible_contains(&["tool_search"]);
    enabled.assert_registered_contains(&[
        "tool_search",
        &ToolName::namespaced("mcp__searchable", "lookup").to_string(),
    ]);

    let reserved_namespace = probe_with(
        |turn| {
            set_feature(turn, Feature::CodeMode, /*enabled*/ true);
            update_turn_settings_for_test(turn, |settings| {
                Arc::make_mut(&mut settings.model_info).supports_search_tool = true;
            });
        },
        ToolPlanInputs {
            tool_runtimes: vec![
                mcp_runtime(
                    "reserved_direct",
                    "tool_search",
                    "inspect",
                    ToolExposure::Direct,
                ),
                mcp_runtime(
                    "reserved_deferred",
                    "tool_search",
                    "tool_search_tool",
                    ToolExposure::Deferred,
                ),
                mcp_runtime(
                    "searchable",
                    "mcp__searchable",
                    "lookup",
                    ToolExposure::Deferred,
                ),
            ],
            ..ToolPlanInputs::default()
        },
    )
    .await;
    reserved_namespace.assert_visible_contains(&["tool_search"]);
    reserved_namespace.assert_registered_contains(&[
        "tool_search",
        &ToolName::namespaced("mcp__searchable", "lookup").to_string(),
    ]);
    reserved_namespace.assert_registered_lacks(&[
        &ToolName::namespaced("tool_search", "inspect").to_string(),
        &ToolName::namespaced("tool_search", "tool_search_tool").to_string(),
    ]);
    assert!(matches!(
        reserved_namespace.visible_spec("tool_search"),
        ToolSpec::ToolSearch { .. }
    ));
}

#[tokio::test]
async fn code_mode_tool_search_requires_experiment_and_model_capability() {
    for tool_mode in [ToolMode::Direct, ToolMode::CodeMode, ToolMode::CodeModeOnly] {
        for experiment_enabled in [false, true] {
            for supports_search_tool in [false, true] {
                let plan = probe_with(
                    |turn| {
                        set_feature(turn, Feature::Collab, /*enabled*/ false);
                        set_feature(turn, Feature::CodeModeToolSearch, experiment_enabled);
                        set_feature(turn, Feature::CodeMode, tool_mode != ToolMode::Direct);
                        set_feature(
                            turn,
                            Feature::CodeModeOnly,
                            tool_mode == ToolMode::CodeModeOnly,
                        );
                        update_turn_settings_for_test(turn, |settings| {
                            Arc::make_mut(&mut settings.model_info).supports_search_tool =
                                supports_search_tool;
                        });
                    },
                    ToolPlanInputs {
                        tool_runtimes: vec![mcp_runtime(
                            "searchable",
                            "mcp__searchable",
                            "lookup",
                            ToolExposure::Deferred,
                        )],
                        ..ToolPlanInputs::default()
                    },
                )
                .await;

                let nested_search_enabled =
                    experiment_enabled && supports_search_tool && tool_mode != ToolMode::Direct;
                assert_eq!(
                    (
                        plan.tool_mode,
                        plan.registered_names
                            .iter()
                            .any(|name| name == "tool_search"),
                        plan.visible_names.iter().any(|name| name == "tool_search"),
                        plan.code_mode_tool_names.get("tool_search").cloned(),
                    ),
                    (
                        tool_mode,
                        supports_search_tool,
                        supports_search_tool && tool_mode != ToolMode::CodeModeOnly,
                        nested_search_enabled.then(|| ToolName::plain("tool_search")),
                    ),
                    "tool mode {tool_mode:?}, experiment {experiment_enabled}, model capability {supports_search_tool}",
                );
                if tool_mode != ToolMode::Direct {
                    let ToolSpec::Freeform(exec) =
                        plan.visible_spec(codex_code_mode::PUBLIC_TOOL_NAME)
                    else {
                        panic!("expected code mode exec tool");
                    };
                    assert_eq!(
                        exec.description.contains("await tools.tool_search("),
                        nested_search_enabled,
                    );
                }
            }
        }
    }
}

#[tokio::test]
async fn code_mode_tool_search_respects_direct_only_functions() {
    for (code_mode_only, nested_search_enabled) in
        [(false, false), (false, true), (true, false), (true, true)]
    {
        let plan = probe_with(
            |turn| {
                set_feature(turn, Feature::Collab, /*enabled*/ false);
                set_feature(turn, Feature::CodeMode, /*enabled*/ true);
                set_feature(turn, Feature::CodeModeOnly, code_mode_only);
                set_feature(turn, Feature::CodeModeToolSearch, nested_search_enabled);
                update_turn_settings_for_test(turn, |settings| {
                    Arc::make_mut(&mut settings.model_info).supports_search_tool = true;
                });
                update_config(turn, |config| {
                    config.code_mode.direct_only_tool_namespaces = vec!["functions".to_string()];
                });
            },
            ToolPlanInputs {
                tool_runtimes: vec![mcp_runtime(
                    "searchable",
                    "mcp__searchable",
                    "lookup",
                    ToolExposure::Deferred,
                )],
                ..ToolPlanInputs::default()
            },
        )
        .await;

        assert_eq!(
            plan.visible_names.iter().any(|name| name == "tool_search"),
            !code_mode_only || nested_search_enabled,
        );
        assert_eq!(
            plan.exposure("tool_search"),
            if nested_search_enabled {
                ToolExposure::DirectModelOnly
            } else {
                ToolExposure::Direct
            },
        );
        assert_eq!(plan.code_mode_tool_names.get("tool_search"), None);
        let ToolSpec::Freeform(exec) = plan.visible_spec(codex_code_mode::PUBLIC_TOOL_NAME) else {
            panic!("expected code mode exec tool");
        };
        assert!(!exec.description.contains("await tools.tool_search("));
    }
}

#[tokio::test]
async fn dynamic_tool_search_does_not_enable_ranked_search_guidance() {
    for (experiment_enabled, supports_search_tool, has_deferred_tools) in [
        (false, false, true),
        (true, false, true),
        (true, true, false),
    ] {
        let plan = probe_with(
            |turn| {
                update_config(turn, |config| {
                    config.experimental_request_user_input_enabled = false;
                });
                set_features(turn, &[Feature::CodeMode, Feature::CodeModeOnly]);
                set_feature(turn, Feature::Collab, /*enabled*/ false);
                set_feature(turn, Feature::CodeModeToolSearch, experiment_enabled);
                update_turn_settings_for_test(turn, |settings| {
                    Arc::make_mut(&mut settings.model_info).supports_search_tool =
                        supports_search_tool;
                });
            },
            ToolPlanInputs {
                dynamic_tools: vec![dynamic_tool(
                    /*namespace*/ None,
                    "tool_search",
                    /*defer_loading*/ false,
                )],
                tool_runtimes: if has_deferred_tools {
                    vec![mcp_runtime(
                        "searchable",
                        "mcp__searchable",
                        "lookup",
                        ToolExposure::Deferred,
                    )]
                } else {
                    Vec::new()
                },
                ..ToolPlanInputs::default()
            },
        )
        .await;

        assert_eq!(
            plan.code_mode_tool_names.get("tool_search"),
            Some(&ToolName::plain("tool_search")),
        );
        let ToolSpec::Freeform(exec) = plan.visible_spec(codex_code_mode::PUBLIC_TOOL_NAME) else {
            panic!("expected code mode exec tool");
        };
        assert!(exec.description.contains("tool_search dynamic tool"));
        assert!(!exec.description.contains("await tools.tool_search("));
    }
}

#[tokio::test]
async fn code_mode_tool_search_respects_exclusions_and_requires_deferred_tools() {
    for (exclude_functions, deferred_server_tools, deferred_resource_tools) in [
        (true, true, true),
        (false, false, false),
        (false, false, true),
    ] {
        let plan = probe_with(
            |turn| {
                update_config(turn, |config| {
                    config.experimental_request_user_input_enabled = false;
                    if exclude_functions {
                        config.code_mode.excluded_tool_namespaces = vec!["functions".to_string()];
                    }
                });
                set_features(
                    turn,
                    &[
                        Feature::CodeMode,
                        Feature::CodeModeOnly,
                        Feature::CodeModeToolSearch,
                    ],
                );
                set_feature(turn, Feature::Collab, /*enabled*/ false);
                update_turn_settings_for_test(turn, |settings| {
                    let model = Arc::make_mut(&mut settings.model_info);
                    model.supports_search_tool = true;
                    if deferred_resource_tools {
                        model
                            .experimental_supported_tools
                            .push("deferred_mcp_resource_tools".to_string());
                    }
                });
            },
            ToolPlanInputs {
                tool_runtimes: if deferred_server_tools {
                    vec![mcp_runtime(
                        "searchable",
                        "mcp__searchable",
                        "lookup",
                        ToolExposure::Deferred,
                    )]
                } else {
                    Vec::new()
                },
                ..ToolPlanInputs::default()
            },
        )
        .await;

        let has_tool_search = deferred_server_tools || deferred_resource_tools;
        let has_nested_tool_search = has_tool_search && !exclude_functions;
        for name in [
            "list_mcp_resources",
            "list_mcp_resource_templates",
            "read_mcp_resource",
        ] {
            let plain = ToolName::plain(name);
            let namespaced = ToolName::namespaced("mcp_utils", name);
            let (registered, absent, exposure) = if deferred_resource_tools {
                (namespaced, plain, ToolExposure::Deferred)
            } else {
                (plain, namespaced, ToolExposure::Direct)
            };
            assert_eq!(plan.exposure(&registered.to_string()), exposure);
            plan.assert_registered_lacks(&[&absent.to_string()]);
        }
        assert_eq!(
            plan.code_mode_tool_names.contains_key("tool_search"),
            has_nested_tool_search,
        );
        assert_eq!(
            plan.registered_names
                .iter()
                .any(|name| name == "tool_search"),
            has_tool_search,
        );
        let ToolSpec::Freeform(exec) = plan.visible_spec(codex_code_mode::PUBLIC_TOOL_NAME) else {
            panic!("expected code mode exec tool");
        };
        assert_eq!(
            exec.description.contains("await tools.tool_search("),
            has_nested_tool_search,
        );
    }
}

#[tokio::test]
async fn tool_namespaces_info_is_opt_in_and_tracks_mcp_exposure() {
    for (enabled, use_responses_lite) in [(false, true), (true, false), (true, true)] {
        let plan = probe_with(
            |turn| {
                update_config(turn, |config| {
                    config.tool_registry.turn_metadata_includes_tool_info = enabled;
                });
                set_feature(turn, Feature::CodeMode, /*enabled*/ true);
                update_turn_settings_for_test(turn, |settings| {
                    Arc::make_mut(&mut settings.model_info).supports_search_tool = true;
                    Arc::make_mut(&mut settings.model_info).use_responses_lite = use_responses_lite;
                });
            },
            ToolPlanInputs {
                tool_runtimes: vec![
                    mcp_runtime("registry", "mcp__registry", "direct", ToolExposure::Direct),
                    mcp_runtime(
                        "registry",
                        "mcp__registry",
                        "deferred",
                        ToolExposure::Deferred,
                    ),
                ],
                ..ToolPlanInputs::default()
            },
        )
        .await;

        let Some(namespaces) = plan.tool_namespaces_info else {
            assert!(
                !enabled || !use_responses_lite,
                "opted-in Responses Lite planning should return namespaces"
            );
            continue;
        };
        assert!(enabled && use_responses_lite);

        let namespace = namespaces
            .get("mcp__registry")
            .expect("MCP namespace should be included");
        assert_eq!(namespace.name, "mcp__registry");
        assert_eq!(
            namespace.functions.get("direct"),
            Some(&TurnToolFunctionInfo {
                name: "direct".to_string(),
                direct: true,
                code_mode_name: Some("mcp__registry__direct".to_string()),
                deferred: false,
                source: TurnToolSource::Mcp {
                    server_name: "registry".to_string(),
                },
            })
        );
        assert_eq!(
            namespace.functions.get("deferred"),
            Some(&TurnToolFunctionInfo {
                name: "deferred".to_string(),
                direct: false,
                code_mode_name: Some("mcp__registry__deferred".to_string()),
                deferred: true,
                source: TurnToolSource::Mcp {
                    server_name: "registry".to_string(),
                },
            })
        );
    }
}

#[tokio::test]
async fn candidate_model_plan_leaves_selected_model_and_inventory_unchanged() {
    let (_session, mut turn) = make_session_and_context().await;
    set_features(&mut turn, &[Feature::ShellTool, Feature::UnifiedExec]);
    update_config(&mut turn, |config| {
        config.tool_registry.turn_metadata_includes_tool_info = true;
    });
    update_turn_settings_for_test(&mut turn, |settings| {
        let model = Arc::make_mut(&mut settings.model_info);
        model.tool_mode = Some(ToolMode::Direct);
        model.use_responses_lite = true;
        model.shell_type = ConfigShellToolType::Disabled;
        model.apply_patch_tool_type = None;
    });
    let selected_model = Arc::clone(turn.model_info());
    let selected = ToolPlanProbe::from_router(plan_with_model(
        &turn,
        turn.model_info(),
        ToolPlanInputs::default(),
    ));
    let mut candidate_model = selected_model.as_ref().clone();
    candidate_model.tool_mode = Some(ToolMode::CodeModeOnly);
    candidate_model.shell_type = ConfigShellToolType::UnifiedExec;
    candidate_model.apply_patch_tool_type = Some(ApplyPatchToolType::Freeform);
    let candidate = ToolPlanProbe::from_router(plan_with_model(
        &turn,
        &candidate_model,
        ToolPlanInputs::default(),
    ));

    candidate.assert_visible_contains(&["exec", "wait"]);
    candidate.assert_visible_lacks(&["exec_command", "write_stdin", "apply_patch"]);
    candidate.assert_registered_contains(&["exec_command", "write_stdin", "apply_patch"]);
    assert_eq!(candidate.tool_mode, ToolMode::CodeModeOnly);
    assert!(candidate.requires_code_mode_worker);
    assert!(candidate.has_terminal_controls);
    assert_eq!(
        candidate
            .tool_namespaces_info
            .as_ref()
            .expect("candidate inventory")["functions"]
            .functions["apply_patch"],
        TurnToolFunctionInfo {
            name: "apply_patch".to_string(),
            direct: false,
            code_mode_name: Some("apply_patch".to_string()),
            deferred: false,
            source: TurnToolSource::Harness,
        }
    );
    assert_eq!(turn.model_info(), &selected_model);
    assert_eq!(
        ToolPlanProbe::from_router(plan_with_model(
            &turn,
            turn.model_info(),
            ToolPlanInputs::default(),
        )),
        selected,
    );
}

#[tokio::test]
async fn strict_namespace_ownership_requires_tool_namespace_inventory_opt_in() {
    for (enabled, second_exposure) in [
        (false, ToolExposure::Direct),
        (true, ToolExposure::Direct),
        (true, ToolExposure::Hidden),
    ] {
        let (_session, mut turn) = make_session_and_context().await;
        update_config(&mut turn, |config| {
            config.tool_registry.error_on_tool_collisions = true;
            config.tool_registry.turn_metadata_includes_tool_info = enabled;
        });
        update_turn_settings_for_test(&mut turn, |settings| {
            Arc::make_mut(&mut settings.model_info).use_responses_lite = true;
        });
        let step_context = StepContext::for_test(Arc::new(turn));
        let mut registry = build_core_tool_registry(
            step_context.turn.as_ref(),
            step_context.turn.model_info(),
            &step_context.environments,
            step_context.mcp.as_ref(),
            /*tool_suggest_candidates*/ None,
            /*wait_for_environment_tool_config*/ None,
        );
        let runtimes = [
            ("first", "lookup", ToolExposure::Direct),
            ("second", "list", second_exposure),
        ]
        .into_iter()
        .map(|(server_name, tool_name, exposure)| {
            let mut tool = mcp_tool(server_name, "shared", tool_name);
            tool.namespace_description = Some("Shared tools.".to_string());
            RegisteredTool {
                runtime: Arc::new(McpHandler::new(tool).expect("MCP tool spec should build")),
                exposure,
                native_review: Default::default(),
                is_trusted: false,
                model_spec: None,
            }
        })
        .collect();
        let hosted_specs = append_source_tools(
            step_context.turn.as_ref(),
            step_context.turn.model_info(),
            &mut registry,
            runtimes,
            Vec::new(),
            &[],
        );
        let result = super::finalize_tool_router(
            step_context.turn.as_ref(),
            step_context.turn.model_info(),
            registry,
            hosted_specs,
            &Default::default(),
        );

        if enabled && second_exposure != ToolExposure::Hidden {
            let error = result.err().expect("mixed namespace ownership should fail");
            assert!(matches!(
                error.details(),
                CodexErrorDetails::ToolCollision(name) if name == "shared"
            ));
        } else {
            assert!(result.is_ok(), "existing strict behavior should not change");
        }
    }
}

#[tokio::test]
async fn unified_tool_runtimes_preserve_source_order_and_collision_priority() {
    let plan = probe_with(
        |turn| {
            set_features(turn, &[Feature::ShellTool]);
            update_turn_settings_for_test(turn, |settings| {
                Arc::make_mut(&mut settings.model_info).shell_type =
                    ConfigShellToolType::UnifiedExec;
            });
        },
        ToolPlanInputs {
            tool_runtimes: vec![mcp_runtime(
                "registry",
                "mcp__registry",
                "lookup",
                ToolExposure::Direct,
            )],
            extension_tool_executors: vec![
                Arc::new(TestNamespaceExtensionTool {
                    namespace: "mcp__registry",
                    tool_name: "lookup",
                }),
                Arc::new(TestNamespaceExtensionTool {
                    namespace: "registry_extension",
                    tool_name: "lookup",
                }),
            ],
            dynamic_tools: vec![dynamic_tool(
                Some("registry_dynamic"),
                "lookup",
                /*defer_loading*/ false,
            )],
            ..ToolPlanInputs::default()
        },
    )
    .await;

    let expected_source_order = [
        "exec_command",
        "mcp__registry",
        "registry_extension",
        "registry_dynamic",
    ];
    let source_order = plan
        .visible_names
        .iter()
        .map(String::as_str)
        .filter(|name| expected_source_order.contains(name))
        .collect::<Vec<_>>();
    assert_eq!(source_order, expected_source_order);

    let mcp_tool_name = ToolName::namespaced("mcp__registry", "lookup").to_string();
    let extension_tool_name = ToolName::namespaced("registry_extension", "lookup").to_string();
    let dynamic_tool_name = ToolName::namespaced("registry_dynamic", "lookup").to_string();
    plan.assert_registered_contains(&[
        "exec_command",
        &mcp_tool_name,
        &extension_tool_name,
        &dynamic_tool_name,
    ]);
    assert_eq!(
        plan.namespace_function_names("mcp__registry"),
        &["lookup".to_string()]
    );

    let ToolSpec::Namespace(namespace) = plan.visible_spec("mcp__registry") else {
        panic!("expected the MCP namespace to stay visible");
    };
    let [ResponsesApiNamespaceTool::Function(tool)] = namespace.tools.as_slice() else {
        panic!("expected exactly one MCP tool after the extension collision");
    };
    assert_eq!(tool.description, "lookup test tool");
}

#[tokio::test]
async fn strict_tool_collisions_reject_external_and_synthetic_duplicates() {
    let cases = [
        (
            "mcp__registry.lookup",
            ToolPlanInputs {
                tool_runtimes: vec![mcp_runtime(
                    "registry",
                    "mcp__registry",
                    "lookup",
                    ToolExposure::Direct,
                )],
                extension_tool_executors: vec![Arc::new(TestNamespaceExtensionTool {
                    namespace: "mcp__registry",
                    tool_name: "lookup",
                })],
                ..ToolPlanInputs::default()
            },
            false,
            false,
        ),
        (
            "functions.update_plan",
            ToolPlanInputs {
                dynamic_tools: vec![dynamic_tool(
                    /*namespace*/ None,
                    "update_plan",
                    /*defer_loading*/ false,
                )],
                ..ToolPlanInputs::default()
            },
            false,
            false,
        ),
        (
            "functions.exec",
            ToolPlanInputs {
                dynamic_tools: vec![dynamic_tool(
                    /*namespace*/ None,
                    codex_code_mode::PUBLIC_TOOL_NAME,
                    /*defer_loading*/ false,
                )],
                ..ToolPlanInputs::default()
            },
            true,
            false,
        ),
        (
            "functions.tool_search",
            ToolPlanInputs {
                tool_runtimes: vec![mcp_runtime(
                    "registry",
                    "mcp__registry",
                    "lookup",
                    ToolExposure::Deferred,
                )],
                dynamic_tools: vec![dynamic_tool(
                    /*namespace*/ None,
                    codex_tools::TOOL_SEARCH_TOOL_NAME,
                    /*defer_loading*/ false,
                )],
                ..ToolPlanInputs::default()
            },
            false,
            true,
        ),
        (
            "tool_search.tool_search_tool",
            ToolPlanInputs {
                tool_runtimes: vec![mcp_runtime(
                    "reserved",
                    "tool_search",
                    "tool_search_tool",
                    ToolExposure::Deferred,
                )],
                ..ToolPlanInputs::default()
            },
            false,
            true,
        ),
        (
            "tool_search.inspect",
            ToolPlanInputs {
                tool_runtimes: vec![
                    mcp_runtime("reserved", "tool_search", "inspect", ToolExposure::Direct),
                    mcp_runtime(
                        "searchable",
                        "mcp__searchable",
                        "lookup",
                        ToolExposure::Deferred,
                    ),
                ],
                ..ToolPlanInputs::default()
            },
            false,
            true,
        ),
    ];

    let namespace_cases = [
        (ToolExposure::Direct, ToolExposure::Direct, false),
        (ToolExposure::Direct, ToolExposure::Deferred, true),
        (ToolExposure::Deferred, ToolExposure::Deferred, true),
        (ToolExposure::Deferred, ToolExposure::Deferred, false),
    ]
    .map(|(first_exposure, second_exposure, search_enabled)| {
        (
            "shared",
            ToolPlanInputs {
                tool_runtimes: vec![
                    mcp_runtime("first", "shared", "lookup", first_exposure),
                    mcp_runtime("second", "shared", "list", second_exposure),
                ],
                ..ToolPlanInputs::default()
            },
            false,
            search_enabled,
        )
    });

    for (expected_name, inputs, code_mode_enabled, search_enabled) in
        cases.into_iter().chain(namespace_cases)
    {
        let (_session, mut turn) = make_session_and_context().await;
        update_config(&mut turn, |config| {
            config.tool_registry.error_on_tool_collisions = true;
            config.update_plan_enabled = true;
        });
        if code_mode_enabled {
            set_feature(&mut turn, Feature::CodeMode, /*enabled*/ true);
        }
        update_turn_settings_for_test(&mut turn, |settings| {
            Arc::make_mut(&mut settings.model_info).supports_search_tool = search_enabled;
        });
        let turn = Arc::new(turn);
        let step_context = StepContext::for_test(Arc::clone(&turn));
        let mut registry = build_core_tool_registry(
            step_context.turn.as_ref(),
            step_context.turn.model_info(),
            &step_context.environments,
            step_context.mcp.as_ref(),
            inputs.tool_suggest_candidates.as_ref(),
            inputs.wait_for_environment_tool_config.as_ref(),
        );
        let hosted_specs = append_source_tools(
            step_context.turn.as_ref(),
            step_context.turn.model_info(),
            &mut registry,
            inputs.tool_runtimes,
            inputs.extension_tool_executors,
            &inputs.dynamic_tools,
        );

        let error = super::finalize_tool_router(
            step_context.turn.as_ref(),
            step_context.turn.model_info(),
            registry,
            hosted_specs,
            &Default::default(),
        )
        .err()
        .expect("strict tool collision should fail tool planning");
        assert!(matches!(
            error.details(),
            CodexErrorDetails::ToolCollision(name) if name == expected_name
        ));
        assert_eq!(
            error.to_string(),
            format!("duplicate tool: {expected_name}")
        );
    }
}

#[tokio::test]
async fn strict_tool_collisions_allow_multiple_tools_in_one_namespace() {
    let mut undocumented_tool = mcp_tool("shared", "shared", "undocumented");
    undocumented_tool.namespace_description = None;
    let plan = probe_with(
        |turn| {
            update_config(turn, |config| {
                config.tool_registry.error_on_tool_collisions = true;
            });
        },
        ToolPlanInputs {
            tool_runtimes: vec![
                RegisteredTool {
                    runtime: Arc::new(
                        McpHandler::new(undocumented_tool).expect("MCP tool spec should build"),
                    ),
                    exposure: ToolExposure::Direct,
                    native_review: Default::default(),
                    is_trusted: false,
                    model_spec: None,
                },
                mcp_runtime("shared", "shared", "lookup", ToolExposure::Direct),
                mcp_runtime("shared", "shared", "list", ToolExposure::Direct),
            ],
            ..ToolPlanInputs::default()
        },
    )
    .await;

    assert_eq!(
        plan.namespace_function_names("shared"),
        ["list", "lookup", "undocumented"]
    );
    let ToolSpec::Namespace(namespace) = plan.visible_spec("shared") else {
        panic!("expected the shared namespace to stay visible");
    };
    assert_eq!(namespace.description, "Tools from shared.");
}

#[tokio::test]
async fn relaxed_tool_collisions_preserve_first_nonempty_namespace_description() {
    for (first_description, second_description, expected_description) in [
        (
            Some("First namespace description."),
            Some("Second namespace description."),
            "First namespace description.",
        ),
        (
            None,
            Some("Second namespace description."),
            "Second namespace description.",
        ),
        (None, None, "Tools in the shared namespace."),
        (Some(""), Some(" \t\n"), "Tools in the shared namespace."),
    ] {
        let runtime = |name, description: Option<&str>| {
            let mut tool = mcp_tool("shared", "shared", name);
            tool.namespace_description = description.map(str::to_string);
            RegisteredTool {
                runtime: Arc::new(McpHandler::new(tool).expect("MCP tool spec should build")),
                exposure: ToolExposure::Direct,
                native_review: Default::default(),
                is_trusted: false,
                model_spec: None,
            }
        };
        let plan = probe_with(
            |_| {},
            ToolPlanInputs {
                tool_runtimes: vec![
                    runtime("lookup", first_description),
                    runtime("list", second_description),
                ],
                ..ToolPlanInputs::default()
            },
        )
        .await;

        assert_eq!(plan.namespace_function_names("shared"), ["list", "lookup"]);
        let ToolSpec::Namespace(namespace) = plan.visible_spec("shared") else {
            panic!("expected the shared namespace to stay visible");
        };
        assert_eq!(namespace.description, expected_description);
    }
}

#[tokio::test]
async fn strict_tool_collisions_allow_identical_names_in_different_namespaces() {
    let plan = probe_with(
        |turn| {
            update_config(turn, |config| {
                config.tool_registry.error_on_tool_collisions = true;
            });
            set_features(turn, &[Feature::CodeMode, Feature::CodeModeOnly]);
        },
        ToolPlanInputs {
            dynamic_tools: vec![
                dynamic_tool(Some("first"), "lookup", /*defer_loading*/ false),
                dynamic_tool(Some("second"), "lookup", /*defer_loading*/ false),
            ],
            ..ToolPlanInputs::default()
        },
    )
    .await;

    plan.assert_registered_contains(&[
        &ToolName::namespaced("first", "lookup").to_string(),
        &ToolName::namespaced("second", "lookup").to_string(),
    ]);
}

#[tokio::test]
async fn code_mode_uses_the_first_normalized_tool_identity() {
    for (code_mode_only, winner_exposure, shadow_is_deferred) in [
        (false, ToolExposure::Direct, true),
        (false, ToolExposure::Deferred, false),
        (true, ToolExposure::Direct, true),
        (true, ToolExposure::Deferred, false),
    ] {
        let plan = probe_with(
            |turn| {
                update_config(turn, |config| {
                    config.tool_registry.turn_metadata_includes_tool_info = true;
                });
                set_feature(turn, Feature::CodeMode, /*enabled*/ true);
                if code_mode_only {
                    set_feature(turn, Feature::CodeModeOnly, /*enabled*/ true);
                }
                update_turn_settings_for_test(turn, |settings| {
                    Arc::make_mut(&mut settings.model_info).supports_search_tool = true;
                    Arc::make_mut(&mut settings.model_info).use_responses_lite = true;
                });
            },
            ToolPlanInputs {
                tool_runtimes: vec![mcp_runtime(
                    "winner",
                    "normalized-alias",
                    "lookup",
                    winner_exposure,
                )],
                dynamic_tools: vec![dynamic_tool(
                    Some("normalized_alias"),
                    "lookup",
                    shadow_is_deferred,
                )],
                ..ToolPlanInputs::default()
            },
        )
        .await;

        let winner_name = ToolName::namespaced("normalized-alias", "lookup");
        let shadow_name = ToolName::namespaced("normalized_alias", "lookup");
        plan.assert_registered_contains(&[&winner_name.to_string(), &shadow_name.to_string()]);
        assert_eq!(plan.exposure(&winner_name.to_string()), winner_exposure);
        assert_eq!(
            plan.exposure(&shadow_name.to_string()),
            if shadow_is_deferred {
                ToolExposure::Deferred
            } else {
                ToolExposure::Direct
            },
        );

        let tool_namespaces = plan
            .tool_namespaces_info
            .as_ref()
            .expect("opted-in Responses Lite plan should contain the supported tools");
        assert_eq!(
            plan.code_mode_tool_names.get("normalized_alias__lookup"),
            Some(&winner_name),
        );
        assert_eq!(
            tool_namespaces["normalized-alias"].functions["lookup"]
                .code_mode_name
                .as_deref(),
            Some("normalized_alias__lookup"),
        );
        assert!(
            tool_namespaces
                .get("normalized_alias")
                .and_then(|namespace| namespace.functions.get("lookup"))
                .and_then(|function| function.code_mode_name.as_ref())
                .is_none()
        );

        if !code_mode_only && !shadow_is_deferred {
            let ToolSpec::Namespace(namespace) = plan.visible_spec("normalized_alias") else {
                panic!("expected the shadowed dynamic tool to remain directly visible");
            };
            let [ResponsesApiNamespaceTool::Function(shadow)] = namespace.tools.as_slice() else {
                panic!("expected exactly one shadowed dynamic tool");
            };
            assert_eq!(shadow.description, "lookup dynamic tool");
        }

        let ToolSpec::Freeform(exec) = plan.visible_spec(codex_code_mode::PUBLIC_TOOL_NAME) else {
            panic!("expected code mode exec tool");
        };
        assert!(!exec.description.contains("lookup dynamic tool"));
        assert_eq!(
            exec.description.contains("lookup test tool"),
            code_mode_only && winner_exposure == ToolExposure::Direct,
        );
    }
}

#[tokio::test]
async fn deferred_extension_tools_are_discoverable_with_tool_search() {
    let plan = probe_with(
        |turn| {
            update_turn_settings_for_test(turn, |settings| {
                Arc::make_mut(&mut settings.model_info).supports_search_tool = true;
            });
        },
        ToolPlanInputs {
            extension_tool_executors: vec![Arc::new(DeferredExtensionTool)],
            ..ToolPlanInputs::default()
        },
    )
    .await;

    plan.assert_visible_contains(&["tool_search"]);
    plan.assert_visible_lacks(&["extension_echo"]);
    plan.assert_registered_contains(&["extension_echo"]);
    assert_eq!(plan.exposure("extension_echo"), ToolExposure::Deferred);
}

#[tokio::test]
async fn tool_search_cache_rebuilds_when_deferred_sources_change() {
    let cache = ToolSearchHandlerCache::default();

    let (_session, mut first_turn) = make_session_and_context().await;
    set_feature(
        &mut first_turn,
        Feature::DeferredToolWorldState,
        /*enabled*/ false,
    );
    update_turn_settings_for_test(&mut first_turn, |settings| {
        Arc::make_mut(&mut settings.model_info).supports_search_tool = true;
    });
    let first_turn = Arc::new(first_turn);
    let first_step_context = StepContext::for_test(Arc::clone(&first_turn));
    let mut first_registry = build_core_tool_registry(
        first_step_context.turn.as_ref(),
        first_step_context.turn.model_info(),
        &first_step_context.environments,
        first_step_context.mcp.as_ref(),
        /*tool_suggest_candidates*/ None,
        /*wait_for_environment_tool_config*/ None,
    );
    let first_tool = mcp_runtime("first", "mcp__first", "lookup", ToolExposure::Deferred);
    first_registry.register_external_with_exposure(first_tool.runtime, first_tool.exposure);
    let first_router = ToolRouter::from_registry(
        first_step_context.turn.as_ref(),
        first_step_context.turn.model_info(),
        first_registry,
        super::hosted_model_tool_specs(
            first_step_context.turn.as_ref(),
            first_step_context.turn.model_info(),
            /*suppress_native*/ false,
            &[],
        ),
        &cache,
    );
    let first_plan = ToolPlanProbe::from_router(first_router);

    let (_session, mut second_turn) = make_session_and_context().await;
    set_feature(
        &mut second_turn,
        Feature::DeferredToolWorldState,
        /*enabled*/ false,
    );
    update_turn_settings_for_test(&mut second_turn, |settings| {
        Arc::make_mut(&mut settings.model_info).supports_search_tool = true;
    });
    let second_turn = Arc::new(second_turn);
    let second_step_context = StepContext::for_test(Arc::clone(&second_turn));
    let mut second_registry = build_core_tool_registry(
        second_step_context.turn.as_ref(),
        second_step_context.turn.model_info(),
        &second_step_context.environments,
        second_step_context.mcp.as_ref(),
        /*tool_suggest_candidates*/ None,
        /*wait_for_environment_tool_config*/ None,
    );
    let second_tool = mcp_runtime("second", "mcp__second", "lookup", ToolExposure::Deferred);
    second_registry.register_external_with_exposure(second_tool.runtime, second_tool.exposure);
    let second_router = ToolRouter::from_registry(
        second_step_context.turn.as_ref(),
        second_step_context.turn.model_info(),
        second_registry,
        super::hosted_model_tool_specs(
            second_step_context.turn.as_ref(),
            second_step_context.turn.model_info(),
            /*suppress_native*/ false,
            &[],
        ),
        &cache,
    );
    let second_plan = ToolPlanProbe::from_router(second_router);

    let ToolSpec::ToolSearch {
        description: first_description,
        ..
    } = first_plan.visible_spec("tool_search")
    else {
        panic!("expected first tool_search spec");
    };
    assert!(first_description.contains("- first: Tools from first."));
    assert!(!first_description.contains("- second: Tools from second."));

    let ToolSpec::ToolSearch {
        description: second_description,
        ..
    } = second_plan.visible_spec("tool_search")
    else {
        panic!("expected second tool_search spec");
    };
    assert!(second_description.contains("- second: Tools from second."));
    assert!(!second_description.contains("- first: Tools from first."));
}

#[tokio::test]
async fn tool_search_cache_rebuilds_when_deferred_world_state_changes() {
    let cache = ToolSearchHandlerCache::default();

    for world_state_enabled in [false, true, false] {
        let (_session, mut turn) = make_session_and_context().await;
        update_turn_settings_for_test(&mut turn, |settings| {
            Arc::make_mut(&mut settings.model_info).supports_search_tool = true;
        });
        set_feature(
            &mut turn,
            Feature::DeferredToolWorldState,
            world_state_enabled,
        );
        let turn = Arc::new(turn);
        let step_context = StepContext::for_test(Arc::clone(&turn));
        let mut registry = build_core_tool_registry(
            step_context.turn.as_ref(),
            step_context.turn.model_info(),
            &step_context.environments,
            step_context.mcp.as_ref(),
            /*tool_suggest_candidates*/ None,
            /*wait_for_environment_tool_config*/ None,
        );
        let tool = mcp_runtime(
            "calendar",
            "mcp__calendar",
            "lookup",
            ToolExposure::Deferred,
        );
        registry.register_external_with_exposure(tool.runtime, tool.exposure);
        let router = ToolRouter::from_registry(
            step_context.turn.as_ref(),
            step_context.turn.model_info(),
            registry,
            super::hosted_model_tool_specs(
                step_context.turn.as_ref(),
                step_context.turn.model_info(),
                /*suppress_native*/ false,
                &[],
            ),
            &cache,
        );
        let plan = ToolPlanProbe::from_router(router);
        let ToolSpec::ToolSearch { description, .. } = plan.visible_spec("tool_search") else {
            panic!("expected visible tool_search spec");
        };

        assert_eq!(
            description.contains("- calendar: Tools from calendar."),
            !world_state_enabled,
            "tool search cache should follow the deferred world-state feature"
        );
    }
}

#[tokio::test]
async fn request_plugin_install_requires_all_discovery_features() {
    for disabled_feature in [Feature::ToolSuggest, Feature::Apps, Feature::Plugins] {
        let plan = probe_with(
            |turn| {
                set_features(
                    turn,
                    &[Feature::ToolSuggest, Feature::Apps, Feature::Plugins],
                );
                set_feature(turn, disabled_feature, /*enabled*/ false);
            },
            ToolPlanInputs {
                tool_suggest_candidates: Some(plugin_candidates(ToolSuggestPresentation::ListTool)),
                ..ToolPlanInputs::default()
            },
        )
        .await;
        plan.assert_visible_lacks(&[
            "list_available_plugins_to_install",
            "request_plugin_install",
        ]);
    }

    for tool_suggest_candidates in [
        None,
        Some(ToolSuggestCandidates {
            tools: Vec::new(),
            presentation: ToolSuggestPresentation::RecommendationContext,
        }),
    ] {
        let plan = probe_with(
            |turn| {
                set_features(
                    turn,
                    &[Feature::ToolSuggest, Feature::Apps, Feature::Plugins],
                );
            },
            ToolPlanInputs {
                tool_suggest_candidates,
                ..ToolPlanInputs::default()
            },
        )
        .await;
        plan.assert_visible_lacks(&[
            "list_available_plugins_to_install",
            "request_plugin_install",
        ]);
    }

    let enabled = probe_with(
        |turn| {
            set_features(
                turn,
                &[Feature::ToolSuggest, Feature::Apps, Feature::Plugins],
            );
        },
        ToolPlanInputs {
            tool_suggest_candidates: Some(plugin_candidates(ToolSuggestPresentation::ListTool)),
            ..ToolPlanInputs::default()
        },
    )
    .await;
    enabled.assert_visible_contains(&[
        "list_available_plugins_to_install",
        "request_plugin_install",
    ]);
}

#[tokio::test]
async fn request_plugin_install_stays_visible_without_tool_search() {
    let plan = probe_with(
        |turn| {
            update_turn_settings_for_test(turn, |settings| {
                Arc::make_mut(&mut settings.model_info).supports_search_tool = false;
            });
            set_features(
                turn,
                &[Feature::ToolSuggest, Feature::Apps, Feature::Plugins],
            );
        },
        ToolPlanInputs {
            tool_suggest_candidates: Some(plugin_candidates(ToolSuggestPresentation::ListTool)),
            ..ToolPlanInputs::default()
        },
    )
    .await;

    plan.assert_visible_contains(&[
        "list_available_plugins_to_install",
        "request_plugin_install",
    ]);
    plan.assert_visible_lacks(&["tool_search"]);
}

#[tokio::test]
async fn request_plugin_install_description_requires_exhausting_tool_search() {
    let plan = probe_with(
        |turn| {
            set_features(
                turn,
                &[Feature::ToolSuggest, Feature::Apps, Feature::Plugins],
            );
        },
        ToolPlanInputs {
            tool_suggest_candidates: Some(plugin_candidates(
                ToolSuggestPresentation::RecommendationContext,
            )),
            ..ToolPlanInputs::default()
        },
    )
    .await;

    let request_spec = plan.visible_spec("request_plugin_install");
    let ToolSpec::Function(ResponsesApiTool {
        description: request_description,
        ..
    }) = request_spec
    else {
        panic!("expected request_plugin_install function spec");
    };
    assert!(request_description.contains("listed in `<recommended_plugins>`"));
    assert!(request_description.contains("explicitly asks to use a specific plugin"));
    assert!(request_description.contains("Tool search has already been exhausted"));
    assert!(!request_description.contains("`tool_search`"));
    assert!(request_description.contains("DO NOT call this tool in parallel with other tools"));
    assert!(!request_description.contains("list_available_plugins_to_install"));
    assert!(!request_description.contains("github"));
    assert!(has_parameter(request_spec, "plugin_id"));
    assert!(has_parameter(request_spec, "suggest_reason"));
    assert!(!has_parameter(request_spec, "tool_id"));
    assert!(!has_parameter(request_spec, "tool_type"));
    assert!(!has_parameter(request_spec, "action_type"));
    plan.assert_visible_lacks(&["list_available_plugins_to_install"]);
    plan.assert_registered_lacks(&["list_available_plugins_to_install"]);
}

#[tokio::test]
async fn settings_tools_require_root_code_mode_and_an_interactive_client_to_write() {
    let list = ToolName::namespaced("codex_settings", "list").to_string();
    let update = ToolName::namespaced("codex_settings", "update").to_string();
    let direct = probe(|turn| set_features(turn, &[Feature::ConfigTools])).await;
    direct.assert_registered_lacks(&[&list, &update]);

    let features = [Feature::CodeMode, Feature::ConfigTools];
    let child = probe(|turn| {
        set_features(turn, &features);
        turn.root_capabilities_restricted = true;
    })
    .await;
    child.assert_registered_lacks(&[&list, &update]);

    let root = probe(|turn| {
        set_features(turn, &features);
        set_feature(turn, Feature::Collab, /*enabled*/ false);
        update_config(turn, |config| {
            config.experimental_request_user_input_enabled = false;
        });
        update_turn_settings_for_test(turn, |settings| {
            Arc::make_mut(&mut settings.model_info).supports_search_tool = true;
        });
    })
    .await;
    assert_eq!(root.exposure(&list), ToolExposure::Deferred);
    assert_eq!(root.exposure(&update), ToolExposure::Deferred);
    root.assert_visible_lacks(&["tool_search"]);

    let exec = probe(|turn| {
        set_features(turn, &features);
        turn.app_server_client_name = Some("codex_exec".into());
    })
    .await;
    assert_eq!(exec.exposure(&list), ToolExposure::Deferred);
    exec.assert_registered_lacks(&[&update]);

    let excluded = probe(|turn| {
        set_features(turn, &features);
        update_config(turn, |config| {
            config.code_mode.excluded_tool_namespaces = vec!["codex_settings".into()];
        });
    })
    .await;
    excluded.assert_registered_lacks(&[&list, &update]);
}

#[tokio::test]
async fn code_mode_only_exposes_code_executor_and_hides_nested_tools() {
    let input = ToolPlanInputs {
        dynamic_tools: vec![dynamic_tool(
            Some("codex_app"),
            "lookup",
            /*defer_loading*/ false,
        )],
        ..ToolPlanInputs::default()
    };
    let plain = probe_with(|_| {}, input).await;
    assert_eq!(
        plain.namespace_function_names("codex_app"),
        &["lookup".to_string()]
    );
    plain.assert_visible_lacks(&[
        codex_code_mode::PUBLIC_TOOL_NAME,
        codex_code_mode::WAIT_TOOL_NAME,
    ]);
    assert_eq!(
        (plain.tool_mode, plain.requires_code_mode_worker),
        (ToolMode::Direct, false)
    );

    let code_mode_only = probe_with(
        |turn| {
            set_features(turn, &[Feature::CodeMode, Feature::CodeModeOnly]);
        },
        ToolPlanInputs {
            dynamic_tools: vec![dynamic_tool(
                Some("codex_app"),
                "lookup",
                /*defer_loading*/ false,
            )],
            ..ToolPlanInputs::default()
        },
    )
    .await;
    code_mode_only.assert_visible_contains(&[
        codex_code_mode::PUBLIC_TOOL_NAME,
        codex_code_mode::WAIT_TOOL_NAME,
    ]);
    assert_eq!(
        (
            code_mode_only.tool_mode,
            code_mode_only.requires_code_mode_worker
        ),
        (ToolMode::CodeModeOnly, true),
    );
    assert_eq!(
        code_mode_only.namespace_function_names("codex_app"),
        Vec::<String>::new().as_slice()
    );
}

#[tokio::test]
async fn code_mode_all_tools_schema_uses_model_override_before_runtime_feature() {
    for (model_override, runtime_feature, structured) in [
        (None, false, false),
        (None, true, true),
        (Some(true), false, true),
        (Some(false), true, false),
    ] {
        let plan = probe(|turn| {
            set_features(turn, &[Feature::CodeMode]);
            set_feature(turn, Feature::CodeModeAllToolsSchema, runtime_feature);
            update_turn_settings_for_test(turn, |settings| {
                Arc::make_mut(&mut settings.model_info).code_mode_all_tools_schema = model_override;
            });
        })
        .await;
        let ToolSpec::Freeform(exec) = plan.visible_spec(codex_code_mode::PUBLIC_TOOL_NAME) else {
            panic!("expected code mode exec tool");
        };
        assert_eq!(
            exec.description
                .contains("{ name, description, signature }"),
            structured
        );
    }
}

#[tokio::test]
async fn code_mode_config_updates_exec_description() {
    for (configured_yield_time_ms, expected_yield_time_ms) in
        [(None, 30_000), (Some(10_000), 10_000)]
    {
        let plan = probe(|turn| {
            set_features(turn, &[Feature::CodeMode]);
            if let Some(yield_time_ms) = configured_yield_time_ms {
                update_config(turn, |config| {
                    config.code_mode.default_exec_yield_time_ms = yield_time_ms;
                });
            }
        })
        .await;

        let ToolSpec::Freeform(exec) = plan.visible_spec(codex_code_mode::PUBLIC_TOOL_NAME) else {
            panic!("expected code mode exec tool");
        };
        assert!(
            exec.description
                .contains(&format!("Defaults to {expected_yield_time_ms} ms."))
        );
    }
}

#[tokio::test]
async fn code_mode_only_exposes_configured_dynamic_namespace_directly() {
    let plan = probe_with(
        |turn| {
            set_features(turn, &[Feature::CodeMode, Feature::CodeModeOnly]);
            update_turn_settings_for_test(turn, |settings| {
                Arc::make_mut(&mut settings.model_info).supports_search_tool = true;
            });
            update_config(turn, |config| {
                config.code_mode.direct_only_tool_namespaces = vec!["direct_only".to_string()];
            });
        },
        ToolPlanInputs {
            dynamic_tools: vec![dynamic_tool(
                Some("direct_only"),
                "lookup",
                /*defer_loading*/ true,
            )],
            ..ToolPlanInputs::default()
        },
    )
    .await;

    plan.assert_visible_contains(&[
        codex_code_mode::PUBLIC_TOOL_NAME,
        codex_code_mode::WAIT_TOOL_NAME,
        "direct_only",
    ]);
    plan.assert_visible_lacks(&["tool_search"]);
    assert_eq!(
        plan.exposure(&ToolName::namespaced("direct_only", "lookup").to_string()),
        ToolExposure::DirectModelOnly
    );
    let ToolSpec::Namespace(namespace) = plan.visible_spec("direct_only") else {
        panic!("expected direct-only namespace spec");
    };
    let ResponsesApiNamespaceTool::Function(tool) = &namespace.tools[0] else {
        panic!("expected direct-only namespace function tool");
    };
    assert_eq!(tool.defer_loading, None);
    let ToolSpec::Freeform(exec) = plan.visible_spec(codex_code_mode::PUBLIC_TOOL_NAME) else {
        panic!("expected code mode exec tool");
    };
    assert!(!exec.description.contains("direct_only_lookup(args:"));
}

#[tokio::test]
async fn code_mode_only_exposes_default_namespace_tools_directly() {
    let plan = probe(|turn| {
        set_features(turn, &[Feature::CodeMode, Feature::CodeModeOnly]);
        update_config(turn, |config| {
            config.update_plan_enabled = true;
            config.code_mode.direct_only_tool_namespaces = vec!["functions".to_string()];
        });
    })
    .await;

    plan.assert_visible_contains(&["update_plan"]);
    assert_eq!(plan.exposure("update_plan"), ToolExposure::DirectModelOnly);

    let ToolSpec::Freeform(exec) = plan.visible_spec(codex_code_mode::PUBLIC_TOOL_NAME) else {
        panic!("expected code mode exec tool");
    };
    assert!(!exec.description.contains("update_plan(args:"));
}

#[tokio::test]
async fn excluded_deferred_namespaces_do_not_enable_nested_tool_guidance() {
    let plan = probe_with(
        |turn| {
            set_features(turn, &[Feature::CodeMode, Feature::CodeModeOnly]);
            set_feature(turn, Feature::Collab, /*enabled*/ false);
            update_turn_settings_for_test(turn, |settings| {
                Arc::make_mut(&mut settings.model_info).supports_search_tool = true;
            });
            update_config(turn, |config| {
                config.code_mode.excluded_tool_namespaces = vec!["excluded".to_string()];
            });
        },
        ToolPlanInputs {
            dynamic_tools: vec![dynamic_tool(
                Some("excluded"),
                "lookup",
                /*defer_loading*/ true,
            )],
            ..ToolPlanInputs::default()
        },
    )
    .await;

    let ToolSpec::Freeform(exec) = plan.visible_spec(codex_code_mode::PUBLIC_TOOL_NAME) else {
        panic!("expected code mode exec tool");
    };
    assert!(
        exec.description
            .contains("Some deferred nested tools may be omitted")
    );
    assert!(!exec.description.contains("excluded__lookup("));
    plan.assert_registered_contains(&[
        &ToolName::namespaced("excluded", "lookup").to_string(),
        "tool_search",
    ]);
}

#[tokio::test]
async fn code_mode_excludes_configured_namespaces() {
    let plan = probe(|turn| {
        set_features(turn, &[Feature::CodeMode, Feature::RequestPermissionsTool]);
        update_turn_settings_for_test(turn, |settings| {
            Arc::make_mut(&mut settings.model_info).supports_search_tool = false;
        });
        update_config(turn, |config| {
            config.update_plan_enabled = true;
            config.code_mode.excluded_tool_namespaces =
                vec!["functions".to_string(), "permissions".to_string()];
        });
    })
    .await;

    plan.assert_visible_contains(&["update_plan", "permissions"]);
    plan.assert_registered_contains(&[
        "update_plan",
        &ToolName::namespaced("permissions", "request_permissions").to_string(),
    ]);
    assert_eq!(plan.exposure("update_plan"), ToolExposure::Direct);

    let ToolSpec::Freeform(exec) = plan.visible_spec(codex_code_mode::PUBLIC_TOOL_NAME) else {
        panic!("expected code mode exec tool");
    };
    assert!(!exec.description.contains("update_plan(args:"));
}

#[tokio::test]
async fn multi_agent_feature_selects_one_agent_tool_family() {
    let v1 = probe(|turn| {
        set_feature(turn, Feature::Collab, /*enabled*/ true);
        set_feature(turn, Feature::MultiAgentV2, /*enabled*/ false);
    })
    .await;
    v1.assert_visible_contains(&[MULTI_AGENT_V1_NAMESPACE]);
    assert!(v1.can_manage_children);
    v1.assert_visible_lacks(&[
        "spawn_agent",
        "send_input",
        "resume_agent",
        "wait_agent",
        "close_agent",
        "interrupt_agent",
        "send_message",
        "followup_task",
        "assign_task",
        "list_agents",
    ]);
    assert_eq!(
        v1.namespace_function_names(MULTI_AGENT_V1_NAMESPACE),
        &[
            "close_agent".to_string(),
            "resume_agent".to_string(),
            "send_input".to_string(),
            "spawn_agent".to_string(),
            "wait_agent".to_string(),
        ]
    );
    let ToolSpec::Namespace(namespace) = v1.visible_spec(MULTI_AGENT_V1_NAMESPACE) else {
        panic!("expected v1 multi-agent namespace");
    };
    let Some(ResponsesApiNamespaceTool::Function(spawn_agent)) =
        namespace.tools.iter().find(|tool| {
            matches!(
                tool,
                ResponsesApiNamespaceTool::Function(tool) if tool.name == "spawn_agent"
            )
        })
    else {
        panic!("expected v1 spawn_agent function");
    };
    let properties = spawn_agent
        .parameters
        .properties
        .as_ref()
        .expect("spawn_agent should use object params");
    for property in ["model", "reasoning_effort"] {
        assert!(
            properties.contains_key(property),
            "expected v1 spawn_agent to expose `{property}`"
        );
    }
    assert!(!properties.contains_key("agent_type"));
    assert!(!properties.contains_key("service_tier"));

    let v2 = probe(|turn| {
        set_feature(turn, Feature::MultiAgentV2, /*enabled*/ true);
        update_config(turn, |config| {
            config.multi_agent_v2.max_concurrent_threads_per_session = 17;
        });
    })
    .await;
    v2.assert_visible_contains(&[MULTI_AGENT_V2_NAMESPACE]);
    assert!(v2.can_manage_children);
    v2.assert_visible_lacks(&[
        "spawn_agent",
        "send_message",
        "followup_task",
        "wait_agent",
        "interrupt_agent",
        "list_agents",
        "send_input",
        "resume_agent",
        "assign_task",
        "close_agent",
    ]);
    for tool_name in [
        "spawn_agent",
        "send_message",
        "followup_task",
        "wait_agent",
        "interrupt_agent",
        "list_agents",
    ] {
        assert!(
            v2.namespace_function_names(MULTI_AGENT_V2_NAMESPACE)
                .iter()
                .any(|name| name == tool_name),
            "expected {tool_name} in {MULTI_AGENT_V2_NAMESPACE} namespace"
        );
    }
    let ToolSpec::Namespace(namespace) = v2.visible_spec(MULTI_AGENT_V2_NAMESPACE) else {
        panic!("expected {MULTI_AGENT_V2_NAMESPACE} namespace");
    };
    let Some(ResponsesApiNamespaceTool::Function(spawn_agent)) =
        namespace.tools.iter().find(|tool| {
            matches!(
                tool,
                ResponsesApiNamespaceTool::Function(tool) if tool.name == "spawn_agent"
            )
        })
    else {
        panic!("expected spawn_agent in {MULTI_AGENT_V2_NAMESPACE} namespace");
    };
    let spawn_agent_properties = spawn_agent
        .parameters
        .properties
        .as_ref()
        .expect("spawn_agent should use object params");
    for property in ["model", "reasoning_effort"] {
        assert!(spawn_agent_properties.contains_key(property));
    }
    assert!(!spawn_agent_properties.contains_key("agent_type"));
    assert!(!spawn_agent_properties.contains_key("service_tier"));
    let spawn_agent_description = spawn_agent.description.as_str();
    assert!(!spawn_agent_description.contains("max_concurrent_threads_per_session"));
    assert!(spawn_agent_description.contains(
        "Note that passing `fork_turns=\"none\"` will not pass any surrounding context to the spawned subagent"
    ));

    let direct_model_only = probe(|turn| {
        set_features(
            turn,
            &[
                Feature::CodeMode,
                Feature::CodeModeOnly,
                Feature::MultiAgentV2,
            ],
        );
        update_config(turn, |config| {
            config.multi_agent_v2.non_code_mode_only = true;
        });
    })
    .await;
    direct_model_only.assert_visible_contains(&[MULTI_AGENT_V2_NAMESPACE]);
    direct_model_only.assert_visible_lacks(&["spawn_agent", "send_message", "wait_agent"]);
    assert_eq!(
        direct_model_only
            .exposure(&ToolName::namespaced(MULTI_AGENT_V2_NAMESPACE, "spawn_agent").to_string()),
        ToolExposure::DirectModelOnly
    );
}

#[tokio::test]
async fn multi_agent_v2_message_schemas_are_encrypted() {
    let plan = probe(|turn| {
        set_feature(turn, Feature::MultiAgentV2, /*enabled*/ true);
    })
    .await;
    let ToolSpec::Namespace(namespace) = plan.visible_spec(MULTI_AGENT_V2_NAMESPACE) else {
        panic!("expected {MULTI_AGENT_V2_NAMESPACE} namespace");
    };
    for tool_name in ["spawn_agent", "send_message", "followup_task"] {
        let Some(ResponsesApiNamespaceTool::Function(tool)) = namespace.tools.iter().find(|tool| {
            matches!(
                tool,
                ResponsesApiNamespaceTool::Function(tool) if tool.name == tool_name
            )
        }) else {
            panic!("expected {tool_name} in {MULTI_AGENT_V2_NAMESPACE} namespace");
        };
        let properties = tool
            .parameters
            .properties
            .as_ref()
            .expect("tool should use object params");
        assert_eq!(
            properties
                .get("message")
                .and_then(|schema| schema.encrypted),
            Some(true)
        );
    }
}

#[tokio::test]
async fn multi_agent_v2_can_disable_wait_agent() {
    let plan = probe(|turn| {
        set_feature(turn, Feature::MultiAgentV2, /*enabled*/ true);
        update_config(turn, |config| {
            config.multi_agent_v2.wait_agent_enabled = false;
        });
    })
    .await;

    assert_eq!(
        plan.namespace_function_names(MULTI_AGENT_V2_NAMESPACE),
        &[
            "followup_task".to_string(),
            "interrupt_agent".to_string(),
            "list_agents".to_string(),
            "send_message".to_string(),
            "spawn_agent".to_string(),
        ]
    );
    plan.assert_visible_lacks(&["clock"]);
    plan.assert_registered_lacks(&["collaboration.wait_agent", "clock.sleep"]);
    assert!(plan.can_manage_children);
}

#[tokio::test]
async fn tool_mode_selector_overrides_feature_flags() {
    let direct = probe(|turn| {
        set_features(turn, &[Feature::CodeMode, Feature::CodeModeOnly]);
        update_turn_settings_for_test(turn, |settings| {
            Arc::make_mut(&mut settings.model_info).tool_mode = Some(ToolMode::Direct);
        });
    })
    .await;
    direct.assert_visible_lacks(&[
        codex_code_mode::PUBLIC_TOOL_NAME,
        codex_code_mode::WAIT_TOOL_NAME,
    ]);
}

#[tokio::test]
async fn v1_multi_agent_tools_defer_when_tool_search_available() {
    let plan = probe(|turn| {
        set_feature(
            turn,
            Feature::DeferredToolWorldState,
            /*enabled*/ false,
        );
        update_turn_settings_for_test(turn, |settings| {
            Arc::make_mut(&mut settings.model_info).supports_search_tool = true;
        });
        set_feature(turn, Feature::Collab, /*enabled*/ true);
        set_feature(turn, Feature::MultiAgentV2, /*enabled*/ false);
    })
    .await;

    plan.assert_visible_contains(&["tool_search", "list_agent_models"]);
    plan.assert_visible_lacks(&[
        "spawn_agent",
        "send_input",
        "resume_agent",
        "wait_agent",
        "close_agent",
        "interrupt_agent",
    ]);
    for tool_name in [
        "spawn_agent",
        "send_input",
        "resume_agent",
        "wait_agent",
        "close_agent",
    ] {
        let namespaced_tool_name = ToolName::namespaced(MULTI_AGENT_V1_NAMESPACE, tool_name);
        let namespaced_tool_name = namespaced_tool_name.to_string();
        assert!(
            plan.registered_names.contains(&namespaced_tool_name),
            "expected namespaced runtime for {tool_name}"
        );
        assert!(
            !plan
                .registered_names
                .contains(&ToolName::plain(tool_name).to_string()),
            "expected no plain runtime for deferred {tool_name}"
        );
        assert_eq!(plan.exposure(&namespaced_tool_name), ToolExposure::Deferred);
    }
    let ToolSpec::ToolSearch { description, .. } = plan.visible_spec("tool_search") else {
        panic!("expected visible tool_search spec");
    };
    assert!(description.contains("- Multi-agent tools: Spawn and manage sub-agents."));
}

#[tokio::test]
async fn model_lookup_requires_spawn_overrides() {
    let plan = probe(|turn| {
        set_feature(turn, Feature::MultiAgentV2, /*enabled*/ true);
        update_config(turn, |config| {
            config.multi_agent_v2.expose_spawn_agent_model_overrides = false;
        });
    })
    .await;

    plan.assert_registered_lacks(&["list_agent_models"]);
}

#[tokio::test]
async fn multi_agent_v2_can_use_configured_tool_namespace() {
    let namespaced = probe(|turn| {
        set_feature(turn, Feature::MultiAgentV2, /*enabled*/ true);
        update_config(turn, |config| {
            config.multi_agent_v2.tool_namespace = Some("agents".to_string());
        });
    })
    .await;

    namespaced.assert_visible_contains(&["agents"]);
    namespaced.assert_visible_lacks(&["assign_task"]);
    assert!(
        !namespaced
            .registered_names
            .contains(&ToolName::namespaced("agents", "assign_task").to_string()),
        "expected no namespaced runtime for assign_task"
    );
    assert!(
        !namespaced
            .namespace_function_names("agents")
            .iter()
            .any(|name| name == "assign_task"),
        "expected assign_task to be absent from agents namespace"
    );
    for tool_name in [
        "spawn_agent",
        "send_message",
        "followup_task",
        "wait_agent",
        "interrupt_agent",
        "list_agents",
    ] {
        namespaced.assert_visible_lacks(&[tool_name]);
        assert!(
            namespaced
                .registered_names
                .contains(&ToolName::namespaced("agents", tool_name).to_string()),
            "expected namespaced runtime for {tool_name}"
        );
        assert!(
            !namespaced
                .registered_names
                .contains(&ToolName::plain(tool_name).to_string()),
            "expected no plain runtime for {tool_name}"
        );
        assert!(
            namespaced
                .namespace_function_names("agents")
                .iter()
                .any(|name| name == tool_name),
            "expected {tool_name} in agents namespace"
        );
    }
}

#[tokio::test]
async fn multi_agent_v2_namespace_is_supported_by_bedrock_provider() {
    let plan = probe(|turn| {
        set_feature(turn, Feature::MultiAgentV2, /*enabled*/ true);
        update_config(turn, |config| {
            config.multi_agent_v2.tool_namespace = Some("agents".to_string());
        });
        use_bedrock_provider(turn);
    })
    .await;

    plan.assert_visible_contains(&["agents"]);
    plan.assert_visible_lacks(&["spawn_agent", "send_message", "list_agents"]);
    assert!(
        !plan
            .registered_names
            .contains(&ToolName::plain("spawn_agent").to_string())
    );
    assert!(
        plan.registered_names
            .contains(&ToolName::namespaced("agents", "spawn_agent").to_string())
    );
}

#[tokio::test]
async fn multi_agent_v2_bedrock_workers_only_delegate_when_model_supports_v2() {
    for (model, model_multi_agent_version, supports_delegation) in [
        (
            AMAZON_BEDROCK_GPT_5_6_SOL_MODEL_ID,
            Some(MultiAgentVersion::V2),
            true,
        ),
        (
            AMAZON_BEDROCK_GPT_5_6_LUNA_MODEL_ID,
            Some(MultiAgentVersion::V1),
            false,
        ),
        (AMAZON_BEDROCK_GPT_5_5_MODEL_ID, None, false),
    ] {
        let plan = probe(|turn| {
            set_feature(turn, Feature::MultiAgentV2, /*enabled*/ true);
            update_config(turn, |config| {
                config.multi_agent_v2.tool_namespace = Some("agents".to_string());
            });
            use_bedrock_provider(turn);
            update_turn_settings_for_test(turn, |settings| {
                Arc::make_mut(&mut settings.model_info).slug = model.to_string();
                Arc::make_mut(&mut settings.model_info).multi_agent_version =
                    model_multi_agent_version;
            });
            turn.session_source = SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id: ThreadId::new(),
                depth: 1,
                agent_path: Some(AgentPath::try_from("/root/worker").expect("valid agent path")),
                agent_nickname: None,
                agent_role: None,
            });
        })
        .await;

        let spawn_agent_name = ToolName::namespaced("agents", "spawn_agent").to_string();
        let followup_task_name = ToolName::namespaced("agents", "followup_task").to_string();
        assert_eq!(plan.can_manage_children, supports_delegation);
        if supports_delegation {
            plan.assert_visible_contains(&["agents"]);
            plan.assert_registered_contains(&[&spawn_agent_name, &followup_task_name]);
        } else {
            plan.assert_visible_lacks(&["agents"]);
            plan.assert_registered_lacks(&[&spawn_agent_name, &followup_task_name]);
        }
    }
}

#[tokio::test]
async fn multi_agent_catalog_code_mode_follows_tool_mode_and_preserves_runtime_fallback() {
    for (catalog, non_code_mode_only, follows_tool_mode) in [
        (None, true, false),
        (None, false, true),
        (Some(true), true, true),
        (Some(false), false, false),
    ] {
        for tool_mode in [ToolMode::Direct, ToolMode::CodeMode, ToolMode::CodeModeOnly] {
            let plan = probe(|turn| {
                set_feature(turn, Feature::MultiAgentV2, /*enabled*/ true);
                update_config(turn, |config| {
                    config.multi_agent_v2.non_code_mode_only = non_code_mode_only;
                    config.multi_agent_v2.tool_namespace = Some("agents".to_string());
                });
                update_turn_settings_for_test(turn, |settings| {
                    let model = Arc::make_mut(&mut settings.model_info);
                    model.tool_mode = Some(tool_mode);
                    model.multi_agent_tools_in_code_mode = catalog;
                });
            })
            .await;
            for name in [
                "spawn_agent",
                "send_message",
                "followup_task",
                "wait_agent",
                "interrupt_agent",
                "list_agents",
            ] {
                assert_eq!(
                    (
                        plan.namespace_function_names("agents")
                            .iter()
                            .any(|tool| tool == name),
                        plan.code_mode_tool_names
                            .contains_key(&format!("agents__{name}")),
                    ),
                    (
                        !follows_tool_mode || tool_mode != ToolMode::CodeModeOnly,
                        follows_tool_mode && tool_mode != ToolMode::Direct,
                    ),
                    "{name}: catalog={catalog:?}, non_code_mode_only={non_code_mode_only}, mode={tool_mode:?}",
                );
            }
        }
    }
}

#[tokio::test]
async fn code_mode_only_can_expose_namespaced_multi_agent_v2_as_normal_tools() {
    let plan = probe(|turn| {
        set_features(
            turn,
            &[
                Feature::CodeMode,
                Feature::CodeModeOnly,
                Feature::MultiAgentV2,
            ],
        );
        update_config(turn, |config| {
            config.multi_agent_v2.non_code_mode_only = true;
            config.multi_agent_v2.tool_namespace = Some("agents".to_string());
        });
    })
    .await;

    assert_eq!(
        plan.visible_names,
        vec![
            "exec",
            "wait",
            "list_agent_models",
            "agents",
            // Hosted Responses tool.
            "web_search",
        ]
    );
    assert!(
        !plan
            .namespace_function_names("agents")
            .iter()
            .any(|name| name == "assign_task"),
        "expected assign_task to be absent from agents namespace"
    );
    for tool_name in [
        "spawn_agent",
        "send_message",
        "followup_task",
        "wait_agent",
        "interrupt_agent",
        "list_agents",
    ] {
        assert!(
            plan.namespace_function_names("agents")
                .iter()
                .any(|name| name == tool_name),
            "expected {tool_name} in agents namespace"
        );
    }
}

#[tokio::test]
async fn search_mcp_keeps_native_for_api_keys_and_required_standalone() {
    let (_session, mut turn) = make_session_and_context().await;
    set_feature(&mut turn, Feature::Apps, /*enabled*/ true);
    update_config(&mut turn, |config| config.use_search_mcp = Some(true));
    assert!(!super::suppress_native_search(&turn, turn.apps_enabled()));

    use_chatgpt_auth(&mut turn);
    assert!(super::suppress_native_search(&turn, turn.apps_enabled()));
    assert!(!super::suppress_native_search(
        &turn, /*apps_enabled*/ false
    ));
    set_web_search_mode(&mut turn, WebSearchMode::Live);
    update_config(&mut turn, |config| {
        config.features = crate::config::ManagedFeatures::from_configured(
            config.features.get().clone(),
            Some(codex_config::Sourced {
                value: toml::from_str("standalone_web_search = true").unwrap(),
                source: codex_config::RequirementSource::Unknown,
            }),
        )
        .unwrap();
    });

    for standalone_available in [false, true] {
        let mut inputs = ToolPlanInputs::default();
        if standalone_available {
            inputs
                .extension_tool_executors
                .push(Arc::new(TestNamespaceExtensionTool {
                    namespace: "web",
                    tool_name: "run",
                }));
        }
        let plan = ToolPlanProbe::from_router(plan_with_model(&turn, turn.model_info(), inputs));
        assert_eq!(
            (
                plan.visible_names.iter().any(|name| name == "web_search"),
                plan.registered_names.iter().any(|name| name == "webrun"),
            ),
            (!standalone_available, standalone_available),
            "standalone_available={standalone_available}"
        );
    }
}

#[tokio::test]
async fn search_mcp_assignment_skips_native_tools_without_discovery() {
    for standalone in [false, true] {
        for choice in [None, Some(false), Some(true)] {
            let plan = probe_with(
                |turn| {
                    use_chatgpt_auth(turn);
                    set_feature(turn, Feature::Apps, /*enabled*/ true);
                    set_feature(turn, Feature::StandaloneWebSearch, standalone);
                    set_web_search_mode(turn, WebSearchMode::Live);
                    update_config(turn, |config| config.use_search_mcp = choice);
                },
                ToolPlanInputs {
                    extension_tool_executors: vec![Arc::new(TestNamespaceExtensionTool {
                        namespace: "web",
                        tool_name: "run",
                    })],
                    ..Default::default()
                },
            )
            .await;
            assert_eq!(
                (
                    plan.visible_names.iter().any(|name| name == "web_search"),
                    plan.registered_names.iter().any(|name| name == "webrun"),
                ),
                (
                    choice != Some(true) && !standalone,
                    choice != Some(true) && standalone,
                ),
                "standalone={standalone}, use_search_mcp={choice:?}"
            );
        }
    }
}

#[tokio::test]
async fn search_mcp_respects_explicit_apps_policy() -> anyhow::Result<()> {
    core_test_support::skip_if_no_network!(Ok(()));
    let server = core_test_support::responses::start_mock_server().await;
    let apps =
        core_test_support::apps_test_server::AppsTestServer::mount_search_mcp(&server, "web_run")
            .await?;
    for (policy, expected_exposure) in [
        (None, None),
        (Some("enabled = false"), None),
        (Some("tools.web_run.enabled = false"), None),
        (Some("open_world_enabled = false"), None),
        (
            Some("open_world_enabled = false\ntools.web_run.enabled = true"),
            Some(ToolExposure::Direct),
        ),
        (
            Some(r#"omit_tools_from = ["direct", "code_mode"]"#),
            Some(ToolExposure::DeferredModelOnly),
        ),
    ] {
        let step = search_mcp_plan(&apps.chatgpt_base_url, ToolMode::Direct, |config| {
            if let Some(policy) = policy {
                let connector = codex_api::SEARCH_MCP_CONNECTOR_ID;
                let layer = toml::from_str(&format!("[apps.{connector}]\n{policy}"))
                    .expect("valid Search app policy");
                config.config_layer_stack = config
                    .config_layer_stack
                    .clone()
                    .with_session_config(layer)
                    .expect("apply Search app policy");
            } else {
                config
                    .features
                    .disable(Feature::Apps)
                    .expect("disable Apps");
            }
        })
        .await?;
        let tool = registered_search_web_run(&step);
        assert!(
            policy.is_none() || tool.is_some(),
            "discovery for {policy:?}"
        );
        assert_eq!(
            tool.filter(|name| step.tool_router.exposes_tool(name))
                .and_then(|name| step.tool_router.tool_exposure_for_test(&name)),
            expected_exposure,
            "Search MCP exposure for {policy:?}"
        );
        if policy.is_none() {
            assert!(
                step.tool_router
                    .exposes_tool(&ToolName::namespaced("web", "run"))
            );
        } else {
            assert_search_mcp_plan_has_no_native_search(&step);
        }
    }
    Ok(())
}

#[tokio::test]
async fn search_mcp_code_mode_defers_only_in_strict_mode() -> anyhow::Result<()> {
    core_test_support::skip_if_no_network!(Ok(()));
    let server = core_test_support::responses::start_mock_server().await;
    let apps =
        core_test_support::apps_test_server::AppsTestServer::mount_search_mcp(&server, "web_run")
            .await?;
    for strict in [false, true] {
        let step = search_mcp_plan(&apps.chatgpt_base_url, ToolMode::CodeModeOnly, |config| {
            for feature in [Feature::CodeMode, Feature::CodeModeOnly] {
                config.features.enable(feature).expect("enable Code Mode");
            }
            if strict {
                config
                    .features
                    .enable(Feature::CodeModeOnlyStrictThirdPartyTools)
                    .expect("enable strict third-party tool exposure");
            } else {
                config
                    .features
                    .disable(Feature::CodeModeOnlyStrictThirdPartyTools)
                    .expect("disable strict third-party tool exposure");
            }
        })
        .await?;
        let tool = registered_search_web_run(&step).expect("official Search registration");
        let router = &step.tool_router;
        assert_eq!(router.tool_mode(), ToolMode::CodeModeOnly);
        assert_eq!(
            router
                .tool_exposure_for_test(&tool)
                .map(ToolExposure::is_deferred),
            Some(strict),
            "ordinary Search deferral with strict={strict}"
        );
        assert!(
            router
                .code_mode_tool_names()
                .values()
                .any(|name| name == &tool),
            "{tool} must be callable through Code Mode with strict={strict}"
        );
        assert_search_mcp_plan_has_no_native_search(&step);
    }
    Ok(())
}

async fn search_mcp_plan(
    apps_base_url: &str,
    mode: ToolMode,
    configure: impl FnOnce(&mut crate::config::Config),
) -> anyhow::Result<Arc<StepContext>> {
    let home = tempfile::tempdir()?;
    let (mut session, _, _) =
        crate::session::tests::make_session_and_context_with_auth_config_home_and_rx(
            CodexAuth::create_dummy_chatgpt_auth_for_testing(),
            Vec::new(),
            home.path(),
            |config| {
                config.chatgpt_base_url = apps_base_url.to_owned();
                config.features.enable(Feature::Apps).expect("enable Apps");
                config.use_search_mcp = Some(true);
                config
                    .web_search_mode
                    .set(WebSearchMode::Live)
                    .expect("enable ordinary web search");
                config
                    .features
                    .enable(Feature::StandaloneWebSearch)
                    .expect("enable the native extension for the fixture");
                configure(config);
            },
        )
        .await;
    let mut extensions = codex_extension_api::ExtensionRegistryBuilder::new();
    extensions.tool_contributor(Arc::new(NativeSearchPlanContributor));
    Arc::get_mut(&mut session)
        .expect("new test session")
        .services
        .extensions = Arc::new(extensions.build());

    let mut turn = session.new_default_turn().await;
    let context = Arc::get_mut(&mut turn).expect("new test turn");
    context.code_mode_available = true;
    update_turn_settings_for_test(context, |settings| {
        let model = Arc::make_mut(&mut settings.model_info);
        model.supports_search_tool = true;
        model.tool_mode = Some(mode);
    });
    if turn.apps_enabled() {
        session
            .wait_for_mcp_server(&McpServerKey::unscoped(
                codex_mcp::CODEX_APPS_MCP_SERVER_NAME,
            ))
            .await;
    }
    let step = session
        .capture_step_context_with_required_mcp_servers(
            turn,
            &tokio_util::sync::CancellationToken::new(),
            &[],
            &Default::default(),
        )
        .await?;
    session.services.mcp_runtime.shutdown().await;
    Ok(step)
}

struct NativeSearchPlanContributor;

impl codex_extension_api::ToolContributor for NativeSearchPlanContributor {
    fn tools(
        &self,
        _session_store: &codex_extension_api::ExtensionData,
        _thread_store: &codex_extension_api::ExtensionData,
    ) -> Vec<Arc<dyn ToolExecutor>> {
        vec![Arc::new(TestNamespaceExtensionTool {
            namespace: "web",
            tool_name: "run",
        })]
    }
}

fn registered_search_web_run(step: &StepContext) -> Option<ToolName> {
    let server = McpServerKey::unscoped(codex_mcp::CODEX_APPS_MCP_SERVER_NAME);
    let registration = step.mcp.prepare_call(&server, "search_service.web_run")?;
    assert!(registration.is_host_owned_apps());
    let tool = registration.tool_info();
    assert_eq!(
        tool.connector_id.as_deref(),
        Some(codex_api::SEARCH_MCP_CONNECTOR_ID)
    );
    Some(tool.canonical_tool_name())
}

fn assert_search_mcp_plan_has_no_native_search(step: &StepContext) {
    let router = &step.tool_router;
    assert!(step.turn.provider.capabilities().web_search);
    assert!(
        router
            .registered_tool(&ToolName::namespaced("web", "run"))
            .is_none(),
        "native standalone search must not register for an assigned MCP route"
    );
    assert!(
        !router
            .model_visible_specs()
            .iter()
            .any(|spec| matches!(spec, ToolSpec::WebSearch { .. })),
        "native hosted search must not appear for an assigned MCP route"
    );
}

#[tokio::test]
async fn hosted_web_search_fallback_follows_winning_browser_runtime() {
    let plan = probe_with(
        |turn| {
            set_feature(turn, Feature::StandaloneWebSearch, /*enabled*/ true);
            set_web_search_mode(turn, WebSearchMode::Live);
        },
        ToolPlanInputs {
            tool_runtimes: vec![mcp_runtime(
                "browser_collision",
                "web",
                "run",
                ToolExposure::Direct,
            )],
            extension_tool_executors: vec![Arc::new(TestNamespaceExtensionTool {
                namespace: "web",
                tool_name: "run",
            })],
            ..ToolPlanInputs::default()
        },
    )
    .await;

    let ToolSpec::Namespace(namespace) = plan.visible_spec("web") else {
        panic!("expected the winning browser namespace");
    };
    assert_eq!(namespace.description, "Tools from browser_collision.");
    plan.assert_visible_contains(&["web_search"]);
}

#[tokio::test]
async fn hosted_web_search_and_standalone_image_generation_follow_runtime_gates() {
    let image_generation_tool = Arc::new(TestNamespaceExtensionTool {
        namespace: "image_gen",
        tool_name: "imagegen",
    });
    let image_generation = probe_with(
        |turn| {
            use_chatgpt_auth(turn);
            update_turn_settings_for_test(turn, |settings| {
                Arc::make_mut(&mut settings.model_info).input_modalities =
                    vec![InputModality::Image];
            });
        },
        ToolPlanInputs {
            extension_tool_executors: vec![image_generation_tool.clone()],
            ..Default::default()
        },
    )
    .await;
    image_generation.assert_visible_contains(&["image_gen"]);

    let extension_disabled = probe_with(
        |turn| {
            use_chatgpt_auth(turn);
            set_feature(turn, Feature::ImageGeneration, /*enabled*/ false);
            update_turn_settings_for_test(turn, |settings| {
                Arc::make_mut(&mut settings.model_info).input_modalities =
                    vec![InputModality::Image];
            });
        },
        ToolPlanInputs {
            extension_tool_executors: vec![image_generation_tool.clone()],
            ..Default::default()
        },
    )
    .await;
    extension_disabled.assert_visible_lacks(&["image_gen"]);

    let text_only_model = probe_with(
        |turn| {
            use_chatgpt_auth(turn);
            update_turn_settings_for_test(turn, |settings| {
                Arc::make_mut(&mut settings.model_info).input_modalities = vec![];
            });
        },
        ToolPlanInputs {
            extension_tool_executors: vec![image_generation_tool.clone()],
            ..Default::default()
        },
    )
    .await;
    text_only_model.assert_visible_lacks(&["image_gen"]);

    let unsupported_provider = probe_with(
        |turn| {
            use_bedrock_provider(turn);
            update_turn_settings_for_test(turn, |settings| {
                Arc::make_mut(&mut settings.model_info).input_modalities =
                    vec![InputModality::Image];
            });
        },
        ToolPlanInputs {
            extension_tool_executors: vec![image_generation_tool],
            ..Default::default()
        },
    )
    .await;
    unsupported_provider.assert_visible_lacks(&["image_gen"]);

    let live_web_search = probe(|turn| {
        set_web_search_mode(turn, WebSearchMode::Live);
        update_turn_settings_for_test(turn, |settings| {
            Arc::make_mut(&mut settings.model_info).web_search_tool_type =
                WebSearchToolType::TextAndImage;
        });
    })
    .await;
    assert_eq!(
        live_web_search.visible_spec("web_search"),
        &ToolSpec::WebSearch {
            external_web_access: Some(true),
            indexed_web_access: None,
            filters: None,
            user_location: None,
            search_context_size: None,
            search_content_types: Some(vec!["text".to_string(), "image".to_string()]),
        }
    );

    let code_mode_only = probe(|turn| {
        use_chatgpt_auth(turn);
        set_features(turn, &[Feature::CodeModeOnly, Feature::MultiAgentV2]);
        set_web_search_mode(turn, WebSearchMode::Live);
        update_turn_settings_for_test(turn, |settings| {
            Arc::make_mut(&mut settings.model_info).input_modalities = vec![InputModality::Image];
        });
    })
    .await;
    assert_eq!(
        code_mode_only.visible_names,
        vec![
            // Code-mode entrypoints.
            codex_code_mode::PUBLIC_TOOL_NAME,
            codex_code_mode::WAIT_TOOL_NAME,
            // Multi-agent v2 tools.
            "list_agent_models",
            MULTI_AGENT_V2_NAMESPACE,
            // Hosted Responses tools.
            "web_search",
        ]
    );

    let standalone_web_search_without_web_run = probe(|turn| {
        set_feature(turn, Feature::StandaloneWebSearch, /*enabled*/ true);
        set_web_search_mode(turn, WebSearchMode::Live);
    })
    .await;
    standalone_web_search_without_web_run.assert_visible_contains(&["web_search"]);

    let standalone_web_search_with_dynamic_web_run = probe_with(
        |turn| {
            set_feature(turn, Feature::StandaloneWebSearch, /*enabled*/ true);
            set_web_search_mode(turn, WebSearchMode::Live);
        },
        ToolPlanInputs {
            dynamic_tools: vec![dynamic_tool(
                Some("web"),
                "run",
                /*defer_loading*/ false,
            )],
            ..Default::default()
        },
    )
    .await;
    standalone_web_search_with_dynamic_web_run.assert_visible_contains(&["web", "web_search"]);

    let standalone_web_search_with_mcp_web_run = probe_with(
        |turn| {
            set_feature(turn, Feature::StandaloneWebSearch, /*enabled*/ true);
            set_web_search_mode(turn, WebSearchMode::Live);
        },
        ToolPlanInputs {
            tool_runtimes: vec![mcp_runtime(
                "web_server",
                "web",
                "run",
                ToolExposure::Direct,
            )],
            ..Default::default()
        },
    )
    .await;
    standalone_web_search_with_mcp_web_run.assert_visible_contains(&["web", "web_search"]);

    let standalone_web_search = probe_with(
        |turn| {
            set_feature(turn, Feature::StandaloneWebSearch, /*enabled*/ true);
            set_web_search_mode(turn, WebSearchMode::Live);
        },
        ToolPlanInputs {
            extension_tool_executors: vec![Arc::new(TestNamespaceExtensionTool {
                namespace: "web",
                tool_name: "run",
            })],
            ..Default::default()
        },
    )
    .await;
    standalone_web_search.assert_visible_lacks(&["web_search"]);

    let bedrock_cached_web_search = probe(|turn| {
        set_web_search_mode(turn, WebSearchMode::Cached);
        use_bedrock_provider(turn);
        update_turn_settings_for_test(turn, |settings| {
            Arc::make_mut(&mut settings.model_info).web_search_tool_type = WebSearchToolType::Text;
        });
    })
    .await;
    assert_eq!(
        bedrock_cached_web_search.visible_spec("web_search"),
        &ToolSpec::WebSearch {
            external_web_access: Some(false),
            indexed_web_access: None,
            filters: None,
            user_location: None,
            search_context_size: None,
            search_content_types: None,
        }
    );

    let bedrock_with_standalone_web_search = probe(|turn| {
        set_feature(turn, Feature::StandaloneWebSearch, /*enabled*/ true);
        set_web_search_mode(turn, WebSearchMode::Cached);
        use_bedrock_provider(turn);
        update_turn_settings_for_test(turn, |settings| {
            Arc::make_mut(&mut settings.model_info).web_search_tool_type = WebSearchToolType::Text;
        });
    })
    .await;
    bedrock_with_standalone_web_search.assert_visible_contains(&["web_search"]);
    bedrock_with_standalone_web_search.assert_visible_lacks(&["web"]);
}

#[path = "spec_plan_strict_third_party_tests.rs"]
mod strict_third_party;
