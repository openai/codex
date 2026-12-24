use crate::agent::exceeds_thread_spawn_depth_limit;
use crate::agent::next_thread_spawn_depth;
use crate::environment_selection::TurnEnvironmentSnapshot;
use crate::image_preparation::unified_image_budget_enabled;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::tools::code_mode::code_mode_schema_options;
use crate::tools::code_mode::execute_spec::create_code_mode_tool;
use crate::tools::effective_tool_mode;
use crate::tools::handlers::ApplyPatchHandler;
use crate::tools::handlers::CodeModeExecuteHandler;
use crate::tools::handlers::CodeModeWaitHandler;
use crate::tools::handlers::ConfigTool;
use crate::tools::handlers::CurrentTimeHandler;
use crate::tools::handlers::DynamicToolHandler;
use crate::tools::handlers::ENVIRONMENT_ID_DESCRIPTION;
use crate::tools::handlers::EnvironmentInfoHandler;
use crate::tools::handlers::ExecCommandHandler;
use crate::tools::handlers::ExecCommandHandlerOptions;
use crate::tools::handlers::GetContextRemainingHandler;
use crate::tools::handlers::LEGACY_ENVIRONMENT_ID_DESCRIPTION;
use crate::tools::handlers::ListAvailablePluginsToInstallHandler;
use crate::tools::handlers::ListMcpResourceTemplatesHandler;
use crate::tools::handlers::ListMcpResourcesHandler;
use crate::tools::handlers::NewContextWindowHandler;
use crate::tools::handlers::PlanHandler;
use crate::tools::handlers::ReadMcpResourceHandler;
use crate::tools::handlers::RequestPermissionsHandler;
use crate::tools::handlers::RequestPluginInstallHandler;
use crate::tools::handlers::RequestUserInputAsyncHandler;
use crate::tools::handlers::RequestUserInputHandler;
use crate::tools::handlers::SendMessageToUserAsyncHandler;
use crate::tools::handlers::SleepHandler;
use crate::tools::handlers::TestSyncHandler;
use crate::tools::handlers::ToolSearchHandlerCache;
use crate::tools::handlers::ViewImageHandler;
use crate::tools::handlers::WaitForEnvironmentHandler;
use crate::tools::handlers::WriteStdinHandler;
use crate::tools::handlers::extension_tools::ExtensionToolAdapter;
use crate::tools::handlers::get_additional_context::GetAdditionalContext;
use crate::tools::handlers::list_agent_models::ListAgentModelsHandler;
use crate::tools::handlers::mcp_resource_spec::DEFERRED_MCP_RESOURCE_TOOLS;
use crate::tools::handlers::mcp_resource_spec::MCP_RESOURCE_NAMESPACE;
use crate::tools::handlers::mcp_resource_spec::McpResourceToolNamespace;
use crate::tools::handlers::mcp_resource_spec::mcp_resource_tool_namespace;
use crate::tools::handlers::multi_agents::CloseAgentHandler;
use crate::tools::handlers::multi_agents::ResumeAgentHandler;
use crate::tools::handlers::multi_agents::SendInputHandler;
use crate::tools::handlers::multi_agents::SpawnAgentHandler;
use crate::tools::handlers::multi_agents::WaitAgentHandler;
use crate::tools::handlers::multi_agents_common::DEFAULT_WAIT_TIMEOUT_MS;
use crate::tools::handlers::multi_agents_common::MAX_WAIT_TIMEOUT_MS;
use crate::tools::handlers::multi_agents_common::MIN_WAIT_TIMEOUT_MS;
use crate::tools::handlers::multi_agents_spec::MULTI_AGENT_V1_NAMESPACE;
use crate::tools::handlers::multi_agents_spec::SpawnAgentToolOptions;
use crate::tools::handlers::multi_agents_spec::WaitAgentTimeoutOptions;
use crate::tools::handlers::multi_agents_v2::FollowupTaskHandler as FollowupTaskHandlerV2;
use crate::tools::handlers::multi_agents_v2::InterruptAgentHandler;
use crate::tools::handlers::multi_agents_v2::ListAgentsHandler as ListAgentsHandlerV2;
use crate::tools::handlers::multi_agents_v2::SendMessageHandler as SendMessageHandlerV2;
use crate::tools::handlers::multi_agents_v2::SpawnAgentHandler as SpawnAgentHandlerV2;
use crate::tools::handlers::multi_agents_v2::StopAgentHandler;
use crate::tools::handlers::multi_agents_v2::WaitAgentHandler as WaitAgentHandlerV2;
use crate::tools::handlers::request_user_input_spec::AsyncUserToolNamespace;
use crate::tools::handlers::request_user_input_spec::MESSAGE_USER_NAMESPACE;
use crate::tools::handlers::request_user_input_spec::REQUEST_USER_INPUT_ASYNC_TOOL_NAME;
use crate::tools::handlers::request_user_input_spec::SEND_MESSAGE_TO_USER_ASYNC_TOOL_NAME;
use crate::tools::handlers::tool_search_spec::ToolSearchSourceListing;
use crate::tools::handlers::view_image_spec::ViewImageToolOptions;
use crate::tools::hosted_spec::WebSearchToolOptions;
use crate::tools::hosted_spec::create_web_search_tool;
use crate::tools::multi_agent_tool::multi_agent_v2_handler;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::NativeReview;
use crate::tools::registry::RegisteredTool;
use crate::tools::registry::ToolExposure;
use crate::tools::registry::ToolRegistry;
use crate::tools::router::ToolRouter;
use crate::tools::tool_namespaces_info::collect_tool_namespaces_info;
use codex_config::types::ImageGenerationSettings;
use codex_connectors::apps_config_from_layer_stack;
use codex_extension_api::ExtensionData;
use codex_extension_api::ToolRestriction;
use codex_features::Feature;
use codex_features::SleepToolMode;
use codex_login::AuthManager;
use codex_mcp::CODEX_APPS_MCP_SERVER_NAME;
use codex_prompts::ResolvedModelMessages;
use codex_protocol::DEFAULT_FUNCTION_NAMESPACE;
use codex_protocol::account::PlanType;
use codex_protocol::config_types::WebSearchMode;
use codex_protocol::dynamic_tools::DynamicToolNamespaceTool;
use codex_protocol::dynamic_tools::DynamicToolSpec;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::models::PermissionProfile;
use codex_protocol::openai_models::ConfigShellToolType;
use codex_protocol::openai_models::InputModality;
use codex_protocol::openai_models::ModelInfo;
use codex_protocol::openai_models::ToolMode;
use codex_protocol::protocol::MultiAgentVersion;
use codex_tools::IndirectNamespacePrefixes;
use codex_tools::ResponsesApiNamespaceTool;
use codex_tools::TOOL_SEARCH_TOOL_NAME;
use codex_tools::ToolEnvironmentMode;
use codex_tools::ToolExecutor;
use codex_tools::ToolExposures;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use codex_tools::can_request_original_image_detail;
use codex_tools::collect_code_mode_exec_prompt_tool_definitions;
use codex_tools::collect_request_plugin_install_entries;
use codex_tools::default_namespace_description;
use codex_tools::request_user_input_available_modes;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::btree_map::Entry;
use std::sync::Arc;
use tracing::instrument;

const IMAGEGEN_TOOL_NAME: &str = "imagegen";

#[derive(Clone, Copy)]
struct CoreToolPlanContext<'a> {
    tool_policy: &'a codex_extension_api::ToolPolicy,
    can_defer_tools: bool,
    turn_context: &'a TurnContext,
    model_info: &'a ModelInfo,
    environments: &'a TurnEnvironmentSnapshot,
    mcp: &'a codex_mcp::McpBinding,
    tool_suggest_candidates: Option<&'a crate::tools::router::ToolSuggestCandidates>,
    wait_for_environment_tool_config: Option<&'a Arc<crate::WaitForEnvironmentToolConfig>>,
    default_agent_type_description: &'a str,
    wait_agent_timeouts: WaitAgentTimeoutOptions,
}

impl CoreToolPlanContext<'_> {
    fn exposure_when_discoverable(&self, registry: &ToolRegistry, name: &ToolName) -> ToolExposure {
        let mode = effective_tool_mode(self.turn_context, self.model_info);
        if exec_enabled(mode, registry) && !is_excluded_from_code_mode(self.turn_context, name) {
            ToolExposure::Deferred
        } else if mode != ToolMode::CodeModeOnly && self.can_defer_tools {
            ToolExposure::DeferredModelOnly
        } else {
            ToolExposure::DirectModelOnly
        }
    }

    fn executor_environment_id_description(&self) -> Option<&'static str> {
        let features = self.turn_context.config.features.get();
        if features.enabled(Feature::PerEnvironmentContext) {
            return Some(ENVIRONMENT_ID_DESCRIPTION);
        }
        // Preserve the legacy tool schema for existing context windows.
        matches!(
            tool_environment_mode(self.environments),
            ToolEnvironmentMode::Multiple
        )
        .then_some(LEGACY_ENVIRONMENT_ID_DESCRIPTION)
    }
}

#[instrument(level = "trace", skip_all)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_tool_router(
    session: &Session,
    turn_context: &TurnContext,
    model_info: &ModelInfo,
    environments: &TurnEnvironmentSnapshot,
    mcp: &Arc<codex_mcp::McpBinding>,
    apps_enabled: bool,
    step_store: &ExtensionData,
    tool_suggest_candidates: Option<&crate::tools::router::ToolSuggestCandidates>,
    dynamic_tools: &[DynamicToolSpec],
) -> CodexResult<ToolRouter> {
    let default_agent_type_description =
        crate::agent::role::spawn_tool_spec::build(&std::collections::BTreeMap::new());
    let wait_for_environment_tool_config = session
        .services
        .thread_extension_data
        .get::<crate::WaitForEnvironmentToolConfig>();
    let restriction = session
        .services
        .extensions
        .host_tool_policy()
        .and_then(|provider| {
            provider(
                &turn_context.config,
                &turn_context.session_source,
                &session.services.session_extension_data,
            )
        });
    let tool_policy = match restriction {
        Some(ToolRestriction::Remove(policy)) => Arc::new(session.tool_policy.intersect(&policy)),
        None => Arc::clone(&session.tool_policy),
    };
    step_store.insert_arc(Arc::clone(&tool_policy));
    let mut registry = ToolRegistry::with_tool_policy(Arc::clone(&tool_policy));
    if tool_policy.dynamic_tools_only {
        // Removing a built-in at runtime could expose a previously shadowed client handler.
        if !session.tool_policy.dynamic_tools_only {
            return Err(CodexErrorDetails::InvalidRequest(
                "dynamic-only tool selection must be established at startup".into(),
            )
            .into());
        }
        append_dynamic_tool_runtimes(dynamic_tools, &mut registry);
        return assemble_tool_router(
            turn_context,
            model_info,
            registry,
            Vec::new(),
            ToolMode::Direct,
            BTreeMap::new(),
            /*exec_definitions*/ None,
        );
    }
    // Don't replace a client search function just to defer tools we can expose directly.
    let can_defer_tools = tool_search_enabled(model_info, &registry)
        && !dynamic_tools.iter().any(|tool| match tool {
            DynamicToolSpec::Function(tool) => tool.name == TOOL_SEARCH_TOOL_NAME,
            DynamicToolSpec::Namespace(namespace) => namespace.name == TOOL_SEARCH_TOOL_NAME,
        });
    let context = CoreToolPlanContext {
        tool_policy: &tool_policy,
        can_defer_tools,
        turn_context,
        model_info,
        environments,
        mcp,
        tool_suggest_candidates,
        wait_for_environment_tool_config: wait_for_environment_tool_config.as_ref(),
        default_agent_type_description: &default_agent_type_description,
        wait_agent_timeouts: wait_agent_timeout_options(turn_context),
    };
    add_core_tool_sources(&context, &mut registry);

    let registered_mcp_tools = session.services.mcp_handler_cache.append_mcp_tools(
        mcp,
        &turn_context.config,
        apps_enabled,
        &mcp.config().mcp_server_catalog,
        can_defer_tools,
        session.services.mcp_manager.shared_definitions(),
        &mut registry,
    );
    apply_mcp_tool_exposure_policy(
        turn_context,
        model_info,
        mcp,
        &registered_mcp_tools,
        &mut registry,
    );
    let suppress_native = suppress_native_search(turn_context, apps_enabled);
    let standalone_web_search_tool = append_extension_tool_executors(
        turn_context,
        model_info,
        suppress_native,
        extension_tool_executors(session, step_store),
        &mut registry,
    );
    append_dynamic_tool_runtimes(dynamic_tools, &mut registry);
    let hosted_specs = hosted_model_tool_specs(
        turn_context,
        model_info,
        suppress_native,
        standalone_web_search_tool.as_slice(),
    );

    let router = finalize_tool_router(
        turn_context,
        model_info,
        registry,
        hosted_specs,
        &session.services.tool_search_handler_cache,
    )?;
    if crate::skills::pathless_host_skills_enabled(turn_context, model_info)
        && router.exposes_tool(&ToolName::namespaced("skills", "read"))
    {
        step_store.insert(codex_skills_extension::PathlessHostSkills);
    }
    // The skill calls both tools by their Code Mode names. Check what those
    // names resolve to after exclusions and collisions.
    let exposes = |tool: ConfigTool| {
        let name = tool.tool_name();
        let key = codex_tools::code_mode_name_for_tool_name(&name);
        router.code_mode_tool_names().get(&key) == Some(&name)
    };
    if turn_context.config.features.enabled(Feature::ConfigTools)
        && exposes(ConfigTool::List)
        && exposes(ConfigTool::Update)
    {
        step_store.insert(codex_skills_extension::ShowSettingsSkill);
    }
    Ok(router)
}

/// Use the effective mode because the model can override the thread's configured mode.
fn code_mode_only_strict_3p_tools(turn_context: &TurnContext, model_info: &ModelInfo) -> bool {
    effective_tool_mode(turn_context, model_info) == ToolMode::CodeModeOnly
        && turn_context
            .config
            .features
            .enabled(Feature::CodeModeOnlyStrictThirdPartyTools)
}

fn apply_mcp_tool_exposure_policy(
    turn_context: &TurnContext,
    model_info: &ModelInfo,
    mcp: &codex_mcp::McpBinding,
    registered_mcp_tools: &HashSet<ToolName>,
    registry: &mut ToolRegistry,
) {
    let mut omitted_exposures_by_tool = HashMap::new();
    let apps_config = apps_config_from_layer_stack(&turn_context.config.config_layer_stack);
    let catalog = &mcp.config().mcp_server_catalog;
    let strict = code_mode_only_strict_3p_tools(turn_context, model_info);
    let can_call_encrypted_tools = turn_context.config.model_provider_id
        == codex_model_provider_info::OPENAI_PROVIDER_ID
        && !strict
        && !crate::guardian::is_basic_session_source(&turn_context.session_source);

    for tool in mcp.tools() {
        let tool_name = tool.canonical_tool_name();
        // Disabled, denied, app-only and over-budget MCP tools are absent from this set.
        if !registered_mcp_tools.contains(&tool_name) {
            continue;
        }
        let encrypted = codex_tools::has_encrypted_arguments(&tool.tool.input_schema);
        let Some(server) = catalog.server(tool.server_key()) else {
            if encrypted {
                registry.remove(&tool_name);
            }
            continue;
        };
        let omitted = omitted_exposures_by_tool
            .entry(tool_name)
            .or_insert_with(|| {
                let connector_omissions = (tool.server_name() == CODEX_APPS_MCP_SERVER_NAME)
                    .then_some(tool.connector_id.as_deref())
                    .flatten()
                    .and_then(|id| apps_config.as_ref()?.apps.get(id))
                    .and_then(|app| app.omit_tools_from.as_deref())
                    .unwrap_or_default();
                let mut omitted = server
                    .config()
                    .omit_tools_from
                    .as_deref()
                    .unwrap_or_default()
                    .iter()
                    .chain(connector_omissions)
                    .copied()
                    .collect::<ToolExposures>();

                if !strict
                    && turn_context.config.use_search_mcp == Some(true)
                    && crate::mcp_tool_exposure::is_search_web_run(tool, catalog)
                    && !omitted.contains(ToolExposures::DIRECT)
                {
                    omitted.insert(ToolExposures::DEFERRED);
                }
                omitted
            });
        if encrypted {
            let supported_connector = server.is_host_owned_apps()
                && codex_connectors::connector_supports_encrypted_arguments(
                    &mcp.config().plugins,
                    tool.connector_id.as_deref(),
                );
            let direct_allowed = !omitted.contains(ToolExposures::DIRECT);
            if can_call_encrypted_tools && supported_connector && direct_allowed {
                // Responses needs a native declaration with encryption markers before tool_search.
                *omitted |= ToolExposures::CODE_MODE | ToolExposures::DEFERRED;
            } else {
                registry.remove(&tool.canonical_tool_name());
            }
        }
    }

    apply_mcp_exposures(
        turn_context,
        model_info,
        &omitted_exposures_by_tool,
        registry,
    );
}

fn apply_mcp_exposures(
    turn_context: &TurnContext,
    model_info: &ModelInfo,
    omitted_exposures_by_tool: &HashMap<ToolName, ToolExposures>,
    registry: &mut ToolRegistry,
) {
    let strict = code_mode_only_strict_3p_tools(turn_context, model_info);
    let search_enabled = tool_search_enabled(model_info, registry);
    let mode = effective_tool_mode(turn_context, model_info);
    let can_exec = exec_enabled(mode, registry);
    for tool in registry.entries_mut() {
        let tool_name = tool.runtime.tool_name();
        let Some(omitted_exposures) = omitted_exposures_by_tool.get(&tool_name) else {
            continue;
        };
        // Registration marks aggregate overflow model-only. Preserve the
        // original catalog when top-level MCP search is unavailable.
        let native_only = tool.exposure == ToolExposure::DeferredModelOnly;
        if native_only && (mode == ToolMode::CodeModeOnly || !search_enabled) {
            tool.exposure = ToolExposure::Hidden;
            continue;
        }
        if strict {
            // Ignore MCP/app omit_tools_from; eligible tools must stay deferred in exec.
            // Log conflicts without adding a warning to the model's prompt.
            if omitted_exposures.intersects(ToolExposures::DEFERRED | ToolExposures::CODE_MODE) {
                tracing::warn!(
                    tool_name = %tool_name,
                    "Ignoring MCP/app omit_tools_from because code_mode_only_strict_3p_tools is enabled"
                );
            }
            continue;
        }
        let tool_name = tool_name.with_default_namespace();

        let mut exposures = ToolExposures::ALL.difference(*omitted_exposures);
        if tool_name.namespace.as_ref().is_some_and(|namespace| {
            turn_context
                .config
                .code_mode
                .direct_only_tool_namespaces
                .contains(namespace)
        }) {
            exposures = exposures.difference(ToolExposures::DEFERRED | ToolExposures::CODE_MODE);
        }

        if native_only {
            // Overflow may be searchable, but must never displace an admitted
            // tool in the direct or Code Mode catalog.
            exposures &= ToolExposures::DEFERRED;
        }

        // The deferred namespace list skips `functions`, but Code Mode can still
        // advertise those tools through ALL_TOOLS.
        let needs_direct_hint = tool_name.is_default_namespace()
            && (!can_exec
                || !exposures.contains(ToolExposures::CODE_MODE)
                || is_excluded_from_code_mode(turn_context, &tool_name));
        let prefer_direct = exposures.contains(ToolExposures::DIRECT)
            && (!tool.exposure.is_deferred() || needs_direct_hint);
        exposures = if search_enabled
            && !prefer_direct
            && exposures.contains(ToolExposures::DEFERRED)
            && (mode != ToolMode::CodeModeOnly || exposures.contains(ToolExposures::CODE_MODE))
        {
            exposures.difference(ToolExposures::DIRECT)
        } else {
            exposures.difference(ToolExposures::DEFERRED)
        };

        tool.exposure = match (
            exposures.contains(ToolExposures::DIRECT),
            exposures.contains(ToolExposures::DEFERRED),
            exposures.contains(ToolExposures::CODE_MODE),
        ) {
            (false, false, false) => ToolExposure::Hidden,
            (false, false, true) => ToolExposure::CodeModeOnly,
            (true, false, false) => ToolExposure::DirectModelOnly,
            (true, false, true) => ToolExposure::Direct,
            (false, true, false) => ToolExposure::DeferredModelOnly,
            (false, true, true) => ToolExposure::Deferred,
            (true, true, _) => unreachable!("direct and deferred exposure are mutually exclusive"),
        };
    }
}

#[cfg(test)]
#[instrument(level = "trace", skip_all)]
pub(crate) fn build_core_tool_registry(
    turn_context: &TurnContext,
    model_info: &ModelInfo,
    environments: &TurnEnvironmentSnapshot,
    mcp: &codex_mcp::McpBinding,
    tool_suggest_candidates: Option<&crate::tools::router::ToolSuggestCandidates>,
    wait_for_environment_tool_config: Option<&Arc<crate::WaitForEnvironmentToolConfig>>,
) -> ToolRegistry {
    let default_agent_type_description =
        crate::agent::role::spawn_tool_spec::build(&std::collections::BTreeMap::new());
    let mut registry = ToolRegistry::default();
    let context = CoreToolPlanContext {
        tool_policy: &Default::default(),
        can_defer_tools: tool_search_enabled(model_info, &registry),
        turn_context,
        model_info,
        environments,
        mcp,
        tool_suggest_candidates,
        wait_for_environment_tool_config,
        default_agent_type_description: &default_agent_type_description,
        wait_agent_timeouts: wait_agent_timeout_options(turn_context),
    };
    add_core_tool_sources(&context, &mut registry);
    registry
}

#[cfg(test)]
#[instrument(level = "trace", skip_all)]
pub(crate) fn append_source_tools(
    turn_context: &TurnContext,
    model_info: &ModelInfo,
    registry: &mut ToolRegistry,
    mcp_tools: Vec<RegisteredTool>,
    extension_tool_executors: impl IntoIterator<Item = Arc<dyn ToolExecutor>>,
    dynamic_tools: &[DynamicToolSpec],
) -> Vec<ToolSpec> {
    for tool in mcp_tools {
        registry.register_external_with_exposure(tool.runtime, tool.exposure);
    }
    let suppress_native = suppress_native_search(turn_context, turn_context.apps_enabled());
    let standalone_web_search_tool = append_extension_tool_executors(
        turn_context,
        model_info,
        suppress_native,
        extension_tool_executors,
        registry,
    );
    append_dynamic_tool_runtimes(dynamic_tools, registry);
    hosted_model_tool_specs(
        turn_context,
        model_info,
        suppress_native,
        standalone_web_search_tool.as_slice(),
    )
}

#[instrument(level = "trace", skip_all)]
pub(crate) fn extension_tool_executors<'a>(
    session: &'a Session,
    step_store: &'a ExtensionData,
) -> impl Iterator<Item = Arc<dyn ToolExecutor>> + 'a {
    session
        .services
        .extensions
        .tool_contributors()
        .iter()
        .flat_map(move |contributor| {
            contributor.tools_for_step(
                &session.services.session_extension_data,
                &session.services.thread_extension_data,
                step_store,
            )
        })
}

#[instrument(level = "trace", skip_all)]
pub(crate) fn finalize_tool_router(
    turn_context: &TurnContext,
    model_info: &ModelInfo,
    mut registry: ToolRegistry,
    mut hosted_specs: Vec<ToolSpec>,
    tool_search_handler_cache: &ToolSearchHandlerCache,
) -> CodexResult<ToolRouter> {
    let model_messages = ResolvedModelMessages::from_model(model_info);
    model_messages
        .validate_description_prefix_budget()
        .map_err(CodexErrorDetails::InvalidRequest)?;

    hosted_specs.retain(|spec| registry.tool_policy.allows(&ToolName::plain(spec.name())));
    apply_direct_model_only_namespace_overrides(turn_context, &mut registry);
    enforce_strict_3p_tools(turn_context, model_info, &mut registry);
    let tool_mode = effective_tool_mode(turn_context, model_info);
    let code_mode_enabled = matches!(tool_mode, ToolMode::CodeMode | ToolMode::CodeModeOnly);
    if code_mode_enabled {
        for tool_name in [
            ToolName::plain(codex_code_mode::PUBLIC_TOOL_NAME),
            ToolName::plain(codex_code_mode::WAIT_TOOL_NAME),
        ] {
            if registry.remove(&tool_name).is_some() {
                registry.record_collision(tool_name);
            }
        }
    }
    let tool_search_name = ToolName::plain(TOOL_SEARCH_TOOL_NAME);
    // Deferred request and resource tools alone must not displace a client function or
    // MCP namespace. Code Mode can still discover them through ALL_TOOLS.
    let search_owned = registry.entries().any(|tool| {
        let name = tool.runtime.tool_name();
        name == tool_search_name || name.namespace.as_deref() == Some(TOOL_SEARCH_TOOL_NAME)
    });
    let is_request_or_resource_tool = |tool: &RegisteredTool| {
        let name = tool.runtime.tool_name();
        let namespace = crate::tools::handlers::request_tool_namespace(&name.name)
            .or_else(|| mcp_resource_tool_namespace(&name.name));
        tool.is_trusted
            && namespace.is_some_and(|namespace| name.namespace.as_deref() == Some(namespace))
    };
    let search_exposure = if tool_search_enabled(model_info, &registry)
        && registry.entries().any(|tool| {
            tool.runtime.tool_name() != tool_search_name
                && tool.exposure.is_deferred()
                && (!search_owned || !is_request_or_resource_tool(tool))
                && tool.runtime.search_info().is_some()
        }) {
        Some(
            if turn_context
                .config
                .features
                .enabled(Feature::CodeModeToolSearch)
            {
                tool_exposure_with_namespace_override(
                    turn_context,
                    tool_search_name.clone(),
                    ToolExposure::Direct,
                )
            } else {
                ToolExposure::Direct
            },
        )
    } else {
        None
    };
    if search_owned && search_exposure.is_none() {
        for tool in registry.entries_mut() {
            if is_request_or_resource_tool(tool) {
                tool.exposure = match tool.exposure {
                    ToolExposure::DeferredModelOnly => ToolExposure::DirectModelOnly,
                    ToolExposure::Deferred
                        if tool.runtime.tool_name().name
                            == SEND_MESSAGE_TO_USER_ASYNC_TOOL_NAME =>
                    {
                        ToolExposure::Direct
                    }
                    exposure => exposure,
                };
            }
        }
    }
    if search_exposure.is_some() {
        if registry.remove(&tool_search_name).is_some() {
            registry.record_collision(tool_search_name.clone());
        }
        // Special model tools own the namespace matching their wire identity, so
        // regular namespace tools cannot advertise that same model-visible surface.
        let conflicting_tool_names = registry
            .entries()
            .filter_map(|tool| {
                let owned_spec;
                let spec = if let Some(spec) = tool.runtime.immutable_spec() {
                    spec.as_ref()
                } else {
                    owned_spec = tool.runtime.spec();
                    &owned_spec
                };
                let ToolSpec::Namespace(namespace) = spec else {
                    return None;
                };
                (namespace.name == tool_search_name.name).then(|| tool.runtime.tool_name())
            })
            .collect::<Vec<_>>();
        for tool_name in conflicting_tool_names {
            if registry.remove(&tool_name).is_some() {
                registry.record_collision(tool_name);
            }
        }
    }

    registry.apply_functions_namespace_function_prefixes(
        model_messages.functions_namespace_functions_description_prefixes(),
    );

    if let Some(exposure) = search_exposure {
        append_tool_search_executor(
            turn_context,
            &mut registry,
            tool_search_handler_cache,
            exposure,
        );
    }

    let indirect_prefixes = registry
        .indirect_namespace_prefixes(model_messages.indirect_description_prefixes())
        .map_err(|error| CodexErrorDetails::InvalidRequest(error.to_string()))?;
    let (code_mode_tool_names, exec_definitions) =
        register_code_mode_executors(turn_context, model_info, &mut registry, &indirect_prefixes);
    assemble_tool_router(
        turn_context,
        model_info,
        registry,
        hosted_specs,
        tool_mode,
        code_mode_tool_names,
        exec_definitions,
    )
}

fn assemble_tool_router(
    turn_context: &TurnContext,
    model_info: &ModelInfo,
    registry: ToolRegistry,
    hosted_specs: Vec<ToolSpec>,
    tool_mode: ToolMode,
    code_mode_tool_names: BTreeMap<String, ToolName>,
    exec_definitions: Option<Arc<codex_code_mode::ExecDefinitions>>,
) -> CodexResult<ToolRouter> {
    let include_tool_namespaces_info = turn_context
        .config
        .tool_registry
        .turn_metadata_includes_tool_info
        && model_info.use_responses_lite;

    if turn_context.config.tool_registry.error_on_tool_collisions {
        if let Some(tool_name) = registry.first_collision() {
            let namespace = tool_name.namespace.as_deref().unwrap_or("functions");
            let name = format!("{namespace}.{}", tool_name.name);
            return Err(CodexErrorDetails::ToolCollision(name).into());
        }

        let mut namespace_descriptions = BTreeMap::new();
        let mut namespace_owners = BTreeMap::new();
        for tool in registry.entries() {
            let owned_spec;
            let spec = if let Some(spec) = tool.runtime.immutable_spec() {
                spec.as_ref()
            } else {
                owned_spec = tool.runtime.spec();
                &owned_spec
            };
            if include_tool_namespaces_info && tool.exposure != ToolExposure::Hidden {
                let namespace_name = match spec {
                    ToolSpec::Namespace(namespace) => namespace.name.as_str(),
                    ToolSpec::Function(_) | ToolSpec::Freeform(_) => DEFAULT_FUNCTION_NAMESPACE,
                    ToolSpec::ToolSearch { .. } => TOOL_SEARCH_TOOL_NAME,
                    ToolSpec::WebSearch { .. } => continue,
                };
                let owner = tool.runtime.mcp_server_name();
                match namespace_owners.get(namespace_name) {
                    Some(existing_owner) if existing_owner != &owner => {
                        return Err(
                            CodexErrorDetails::ToolCollision(namespace_name.to_string()).into()
                        );
                    }
                    Some(_) => {}
                    None => {
                        namespace_owners.insert(namespace_name.to_string(), owner);
                    }
                }
            }

            let ToolSpec::Namespace(namespace) = spec else {
                continue;
            };
            if namespace.description.trim().is_empty() {
                continue;
            }
            match namespace_descriptions.entry(namespace.name.clone()) {
                Entry::Vacant(entry) => {
                    entry.insert(namespace.description.clone());
                }
                Entry::Occupied(entry) if entry.get() != &namespace.description => {
                    return Err(CodexErrorDetails::ToolCollision(entry.key().clone()).into());
                }
                Entry::Occupied(_) => {}
            }
        }
    }

    let (model_visible_specs, child_management_tools) = if registry.tool_policy.dynamic_tools_only {
        let specs = registry
            .entries()
            .map(|tool| Arc::unwrap_or_clone(tool.spec()))
            .collect();
        (specs, Vec::new())
    } else {
        (
            build_model_visible_specs(
                turn_context,
                model_info,
                &registry,
                &code_mode_tool_names,
                hosted_specs,
            ),
            required_child_management_tool_names(turn_context, model_info),
        )
    };
    let tool_namespaces_info = include_tool_namespaces_info
        .then(|| {
            collect_tool_namespaces_info(&registry, &code_mode_tool_names, &model_visible_specs)
        })
        .filter(|info| !info.is_empty());
    let router = ToolRouter::from_parts(
        registry,
        model_visible_specs,
        tool_mode,
        code_mode_tool_names,
        exec_definitions,
        tool_namespaces_info,
        &child_management_tools,
    );
    // A worker cannot fall back to a final answer. Check its tools after policy
    // and Code Mode filtering, including on resume. It need not manage children.
    let agents = &turn_context.config.multi_agent_v2;
    if turn_context.multi_agent_version == MultiAgentVersion::V3
        && turn_context.session_source.get_agent_path().is_some()
        && !agents.disable_native_tools
    {
        for name in [v3_report_tool(turn_context), "stop_agent"] {
            let tool = ToolName::new(agents.tool_namespace.clone(), name);
            if !router.exposes_tool(&tool)
                || !router
                    .registered_tool(&tool)
                    .is_some_and(|tool| is_native_agent_tool(tool, turn_context))
            {
                return Err(CodexErrorDetails::InvalidRequest(format!(
                    "V3 worker needs `{name}`. Check the multi-agent configuration, model and tool policy."
                ))
                .into());
            }
        }
    }
    Ok(router)
}

fn apply_direct_model_only_namespace_overrides(
    turn_context: &TurnContext,
    registry: &mut ToolRegistry,
) {
    if turn_context
        .config
        .code_mode
        .direct_only_tool_namespaces
        .is_empty()
    {
        return;
    }

    for tool in registry.entries_mut() {
        tool.exposure = tool_exposure_with_namespace_override(
            turn_context,
            tool.runtime.tool_name(),
            tool.exposure,
        );
    }
}

fn tool_exposure_with_namespace_override(
    turn_context: &TurnContext,
    tool_name: ToolName,
    exposure: ToolExposure,
) -> ToolExposure {
    if (exposure.is_available_in_code_mode() || exposure.is_deferred())
        && tool_name
            .with_default_namespace()
            .namespace
            .as_ref()
            .is_some_and(|namespace| {
                turn_context
                    .config
                    .code_mode
                    .direct_only_tool_namespaces
                    .contains(namespace)
            })
    {
        ToolExposure::DirectModelOnly
    } else {
        exposure
    }
}

/// Run after namespace overrides so eligible third-party tools always remain deferred.
fn enforce_strict_3p_tools(
    turn_context: &TurnContext,
    model_info: &ModelInfo,
    registry: &mut ToolRegistry,
) {
    if !code_mode_only_strict_3p_tools(turn_context, model_info) {
        return;
    }

    for tool in registry.entries_mut() {
        // Remaining Hidden entries failed eligibility or budget checks; keep them hidden.
        if !tool.runtime.is_third_party_tool() || tool.exposure == ToolExposure::Hidden {
            continue;
        }
        if tool.exposure != ToolExposure::Deferred {
            tracing::warn!(
                tool_name = %tool.runtime.tool_name().with_default_namespace(),
                "Deferring third-party tool because code_mode_only_strict_3p_tools is enabled"
            );
            tool.exposure = ToolExposure::Deferred;
        }
    }
}

#[instrument(level = "trace", skip_all)]
fn build_model_visible_specs(
    turn_context: &TurnContext,
    model_info: &ModelInfo,
    registry: &ToolRegistry,
    code_mode_tool_names: &BTreeMap<String, ToolName>,
    hosted_specs: Vec<ToolSpec>,
) -> Vec<ToolSpec> {
    let mut specs = Vec::new();
    // Async messaging can still need top-level discovery when exec has its own search.
    let needs_model_search = model_info.deferred_message_user_tools
        && effective_tool_mode(turn_context, model_info) == ToolMode::CodeModeOnly
        && [
            REQUEST_USER_INPUT_ASYNC_TOOL_NAME,
            SEND_MESSAGE_TO_USER_ASYNC_TOOL_NAME,
        ]
        .into_iter()
        .any(|name| {
            registry
                .registered_tool(&ToolName::namespaced(MESSAGE_USER_NAMESPACE, name))
                .is_some_and(|tool| {
                    tool.is_trusted
                        && tool.exposure == ToolExposure::DeferredModelOnly
                        && tool.runtime.search_info().is_some()
                })
        });
    for tool in registry.entries() {
        let tool_name = tool.runtime.tool_name();
        let is_required_model_search = needs_model_search
            && tool_name == ToolName::plain(TOOL_SEARCH_TOOL_NAME)
            && tool.exposure.is_direct()
            && matches!(tool.spec().as_ref(), ToolSpec::ToolSearch { .. });
        let directly_visible = is_directly_visible(turn_context, model_info, tool);
        if !directly_visible && !is_required_model_search {
            continue;
        }
        let mut spec = Arc::unwrap_or_clone(tool.spec());
        if !directly_visible && let ToolSpec::ToolSearch { description, .. } = &mut spec {
            *description = "Search for deferred tools that are callable directly by the model. Use `exec` to discover tools available in Code Mode, including MCP tools.".to_string();
        }
        specs.push(spec_for_model_request(
            turn_context,
            model_info,
            tool,
            &tool_name,
            code_mode_tool_names,
            spec,
        ));
    }
    specs.extend(hosted_specs);

    let mcp_namespaces = registry
        .mcp_namespaces()
        .map(|(_, namespace)| namespace)
        .collect();
    merge_into_namespaces(specs, &mcp_namespaces)
}

fn spec_for_model_request(
    turn_context: &TurnContext,
    model_info: &ModelInfo,
    tool: &RegisteredTool,
    tool_name: &ToolName,
    code_mode_tool_names: &BTreeMap<String, ToolName>,
    mut spec: ToolSpec,
) -> ToolSpec {
    let tool_mode = effective_tool_mode(turn_context, model_info);
    if matches!(tool_mode, ToolMode::CodeMode | ToolMode::CodeModeOnly)
        && tool.exposure.is_available_in_code_mode()
        && !is_excluded_from_code_mode(turn_context, tool_name)
        && codex_code_mode::is_code_mode_nested_tool(spec.name())
        && code_mode_tool_names
            .get(&codex_code_mode::normalize_code_mode_identifier(
                &codex_tools::code_mode_name_for_tool_name(tool_name),
            ))
            .is_some_and(|winner| winner == tool_name)
    {
        let options = code_mode_schema_options(&turn_context.config);
        // Mixed mode embeds the JavaScript declaration in the direct tool's description.
        if let ToolSpec::Function(direct) = &mut spec
            && let Some(nested) = tool.code_mode_spec_override()
            && let ToolSpec::Function(augmented) =
                codex_tools::augment_tool_spec_for_code_mode(nested, options)
        {
            direct.description = augmented.description;
            return spec;
        }
        codex_tools::augment_tool_spec_for_code_mode(spec, options)
    } else {
        spec
    }
}

#[instrument(level = "trace", skip_all)]
fn hosted_model_tool_specs(
    turn_context: &TurnContext,
    model_info: &ModelInfo,
    suppress_native: bool,
    registered_extension_tool_names: &[ToolName],
) -> Vec<ToolSpec> {
    // Responses Lite accepts schemas for client-executed tools, not hosted Responses tools.
    if model_info.use_responses_lite {
        return Vec::new();
    }

    let mut specs = Vec::new();
    let standalone_web_search_available = standalone_web_search_enabled(turn_context, model_info)
        && registered_extension_tool_names.contains(&ToolName::namespaced("web", "run"));
    // `Some(Cached/Live/Disabled)` are the options for mode when standalone search is unavailable
    // and the provider supports hosted search. `None` prevents emitting a hosted search tool.
    let web_search_mode = (!suppress_native
        && !standalone_web_search_available
        && turn_context.provider.capabilities().web_search)
        .then_some(turn_context.config.web_search_mode.value());
    let web_search_config = web_search_mode
        .as_ref()
        .and(turn_context.config.web_search_config.as_ref());
    if let Some(hosted_web_search_tool) = create_web_search_tool(WebSearchToolOptions {
        web_search_mode,
        web_search_config,
        web_search_tool_type: model_info.web_search_tool_type,
    }) {
        specs.push(hosted_web_search_tool);
    }
    specs
}

pub(crate) fn tool_suggest_enabled(turn_context: &TurnContext) -> bool {
    let features = turn_context.config.features.get();
    features.enabled(Feature::ToolSuggest)
        && features.enabled(Feature::Apps)
        && features.enabled(Feature::Plugins)
}

fn multi_agent_v2_enabled(turn_context: &TurnContext) -> bool {
    turn_context.multi_agent_version.uses_v2_runtime()
}

fn model_allows_delegation(turn_context: &TurnContext, model_info: &ModelInfo) -> bool {
    turn_context.session_source.get_agent_path().is_none()
        || model_info
            .multi_agent_version
            .is_some_and(MultiAgentVersion::uses_v2_runtime)
}

fn collab_tools_enabled(turn_context: &TurnContext, model_info: &ModelInfo) -> bool {
    match turn_context.multi_agent_version {
        MultiAgentVersion::Disabled => false,
        MultiAgentVersion::V1 => !exceeds_thread_spawn_depth_limit(
            next_thread_spawn_depth(&turn_context.session_source),
            turn_context.config.agent_max_depth,
        ),
        MultiAgentVersion::V2 => {
            !turn_context.config.multi_agent_v2.disable_native_tools
                && model_allows_delegation(turn_context, model_info)
        }
        MultiAgentVersion::V3 => {
            // Even workers without delegation support need to report results and stop themselves.
            !turn_context.config.multi_agent_v2.disable_native_tools
                && (turn_context.session_source.get_agent_path().is_none()
                    || model_info.multi_agent_version != Some(MultiAgentVersion::Disabled))
        }
    }
}

pub(super) fn is_native_agent_tool(tool: &RegisteredTool, turn: &TurnContext) -> bool {
    let name = tool.runtime.tool_name();
    // The board registers post as a built-in extension. Client and MCP tools can share its name.
    name.namespace == turn.config.multi_agent_v2.tool_namespace
        && (tool.is_trusted || (name.name == "post" && !tool.runtime.is_third_party_tool()))
}

fn v3_report_tool(turn_context: &TurnContext) -> &'static str {
    if turn_context.config.multi_agent_v2.disable_direct_message {
        "post"
    } else {
        "send_message"
    }
}

fn required_child_management_tool_names(
    turn_context: &TurnContext,
    model_info: &ModelInfo,
) -> Vec<ToolName> {
    if !collab_tools_enabled(turn_context, model_info) {
        return Vec::new();
    }

    let (namespace, names): (_, &[&str]) = match turn_context.multi_agent_version {
        MultiAgentVersion::Disabled => return Vec::new(),
        MultiAgentVersion::V1 => (
            Some(MULTI_AGENT_V1_NAMESPACE),
            &["send_input", "wait_agent", "resume_agent", "close_agent"],
        ),
        MultiAgentVersion::V3 => (
            turn_context.config.multi_agent_v2.tool_namespace.as_deref(),
            &[v3_report_tool(turn_context), "stop_agent", "list_agents"],
        ),
        MultiAgentVersion::V2 => (
            turn_context.config.multi_agent_v2.tool_namespace.as_deref(),
            if turn_context.config.multi_agent_v2.disable_direct_message {
                &["interrupt_agent", "list_agents"]
            } else {
                &[
                    "send_message",
                    "followup_task",
                    "interrupt_agent",
                    "list_agents",
                ]
            },
        ),
    };
    let mut tools = names
        .iter()
        .map(|name| ToolName::new(namespace.map(str::to_owned), (*name).to_owned()))
        .collect::<Vec<_>>();
    if multi_agent_v2_enabled(turn_context) && turn_context.config.multi_agent_v2.wait_agent_enabled
    {
        tools.push(ToolName::new(namespace.map(str::to_owned), "wait_agent"));
    }
    tools
}

fn image_generation_available(turn_context: &TurnContext, model_info: &ModelInfo) -> bool {
    if !turn_context
        .config
        .features
        .get()
        .enabled(Feature::ImageGeneration)
    {
        return false;
    }

    if turn_context
        .auth_manager
        .as_deref()
        .and_then(AuthManager::auth_cached)
        .and_then(|auth| auth.account_plan_type())
        == Some(PlanType::Free)
    {
        return false;
    }

    if !turn_context.provider.capabilities().image_generation {
        return false;
    }

    if !model_info.input_modalities.contains(&InputModality::Image) {
        return false;
    }

    let provider = turn_context.provider.info();
    provider.uses_openai_actor_authorization()
        || (provider.requires_openai_auth
            && turn_context
                .auth_manager
                .as_deref()
                .is_some_and(AuthManager::current_auth_uses_codex_backend))
}

fn wait_agent_timeout_options(turn_context: &TurnContext) -> WaitAgentTimeoutOptions {
    if multi_agent_v2_enabled(turn_context) {
        return WaitAgentTimeoutOptions {
            default_timeout_ms: turn_context.config.multi_agent_v2.default_wait_timeout_ms,
            min_timeout_ms: turn_context.config.multi_agent_v2.min_wait_timeout_ms,
            max_timeout_ms: turn_context.config.multi_agent_v2.max_wait_timeout_ms,
        };
    }

    WaitAgentTimeoutOptions {
        default_timeout_ms: DEFAULT_WAIT_TIMEOUT_MS,
        min_timeout_ms: MIN_WAIT_TIMEOUT_MS,
        max_timeout_ms: MAX_WAIT_TIMEOUT_MS,
    }
}

fn agent_type_description(
    turn_context: &TurnContext,
    default_agent_type_description: &str,
) -> String {
    let agent_type_description =
        crate::agent::role::spawn_tool_spec::build(&turn_context.config.agent_roles);
    if agent_type_description.is_empty() {
        default_agent_type_description.to_string()
    } else {
        agent_type_description
    }
}

pub(super) fn is_hidden_by_code_mode_only(
    tool_mode: ToolMode,
    tool_name: &ToolName,
    exposure: ToolExposure,
) -> bool {
    tool_mode == ToolMode::CodeModeOnly
        && exposure.is_available_in_code_mode()
        && codex_code_mode::is_code_mode_nested_tool(&codex_tools::code_mode_name_for_tool_name(
            tool_name,
        ))
}

fn is_directly_visible(
    turn_context: &TurnContext,
    model_info: &ModelInfo,
    tool: &RegisteredTool,
) -> bool {
    tool.exposure.is_direct()
        && !is_hidden_by_code_mode_only(
            effective_tool_mode(turn_context, model_info),
            &tool.runtime.tool_name(),
            tool.exposure,
        )
}

fn is_excluded_from_code_mode(turn_context: &TurnContext, tool_name: &ToolName) -> bool {
    let tool_name = tool_name.clone().with_default_namespace();
    tool_name.namespace.as_ref().is_some_and(|namespace| {
        turn_context
            .config
            .code_mode
            .excluded_tool_namespaces
            .contains(namespace)
    })
}

fn exec_enabled(mode: ToolMode, registry: &ToolRegistry) -> bool {
    matches!(mode, ToolMode::CodeMode | ToolMode::CodeModeOnly)
        && registry
            .tool_policy
            .allows(&ToolName::plain(codex_code_mode::PUBLIC_TOOL_NAME))
}

fn tool_search_enabled(model: &ModelInfo, registry: &ToolRegistry) -> bool {
    model.supports_search_tool
        && registry
            .tool_policy
            .allows(&ToolName::plain(TOOL_SEARCH_TOOL_NAME))
}

fn code_mode_tools<'a>(
    turn_context: &'a TurnContext,
    model_info: &'a ModelInfo,
    registry: &'a ToolRegistry,
) -> impl Iterator<Item = (String, Arc<ToolSpec>, &'a RegisteredTool)> {
    let tool_mode = effective_tool_mode(turn_context, model_info);
    let enabled = exec_enabled(tool_mode, registry);
    let mut seen = HashSet::new();
    registry.entries().filter_map(move |tool| {
        if !enabled || !tool.exposure.is_available_in_code_mode() {
            return None;
        }

        let tool_name = tool.runtime.tool_name();
        // Deferred third-party tools still need an exec route to be discoverable.
        if is_excluded_from_code_mode(turn_context, &tool_name)
            && !(code_mode_only_strict_3p_tools(turn_context, model_info)
                && tool.runtime.is_third_party_tool())
        {
            return None;
        }

        let spec = tool
            .code_mode_spec_override()
            .map(Arc::new)
            .unwrap_or_else(|| tool.spec());
        // Derive the name without serializing and augmenting every tool schema.
        let code_mode_name = match spec.as_ref() {
            ToolSpec::Function(_) | ToolSpec::Freeform(_) => {
                codex_tools::code_mode_name_for_tool_name(&tool_name)
            }
            ToolSpec::Namespace(namespace) if !namespace.tools.is_empty() => {
                codex_tools::code_mode_name_for_tool_name(&tool_name)
            }
            ToolSpec::ToolSearch { .. }
                if turn_context
                    .config
                    .features
                    .enabled(Feature::CodeModeToolSearch) =>
            {
                codex_tools::code_mode_name_for_tool_name(&tool_name)
            }
            ToolSpec::Namespace(_) | ToolSpec::ToolSearch { .. } | ToolSpec::WebSearch { .. } => {
                return None;
            }
        };
        if !codex_code_mode::is_code_mode_nested_tool(&code_mode_name) {
            return None;
        }
        let code_mode_name = codex_code_mode::normalize_code_mode_identifier(&code_mode_name);
        if !seen.insert(code_mode_name.clone()) {
            tracing::warn!(
                tool_name = %tool_name,
                code_mode_name = %code_mode_name,
                "skipping tool with a duplicate normalized code-mode name"
            );
            return None;
        }
        Some((code_mode_name, spec, tool))
    })
}

fn register_code_mode_executors(
    turn_context: &TurnContext,
    model_info: &ModelInfo,
    registry: &mut ToolRegistry,
    indirect_prefixes: &IndirectNamespacePrefixes<'_>,
) -> (
    BTreeMap<String, ToolName>,
    Option<Arc<codex_code_mode::ExecDefinitions>>,
) {
    let tool_mode = effective_tool_mode(turn_context, model_info);
    if !matches!(tool_mode, ToolMode::CodeMode | ToolMode::CodeModeOnly) {
        return (BTreeMap::new(), None);
    }

    let mut code_mode_tool_names = BTreeMap::new();
    let mut code_mode_nested_tool_specs = Vec::new();
    let mut exec_prompt_tool_specs = Vec::new();
    for (name, spec, tool) in code_mode_tools(turn_context, model_info, registry) {
        code_mode_tool_names.insert(name, tool.runtime.tool_name());
        // Deferred tools need an execution route, but the prompt only describes how
        // to discover them. Direct tools already carry their JavaScript declarations.
        if tool.exposure != ToolExposure::Deferred
            && !is_directly_visible(turn_context, model_info, tool)
        {
            exec_prompt_tool_specs.push(Arc::clone(&spec));
        }
        code_mode_nested_tool_specs.push((spec, tool.cached_runtime().cloned()));
    }

    let deferred_tool_discovery = if code_mode_nested_tool_specs
        .iter()
        .any(|(spec, _)| matches!(spec.as_ref(), ToolSpec::ToolSearch { .. }))
    {
        codex_code_mode::DeferredToolDiscovery::RankedSearch
    } else {
        codex_code_mode::DeferredToolDiscovery::Catalog
    };
    let mut namespace_descriptions = code_mode_namespace_descriptions(&exec_prompt_tool_specs);
    let schema_options = code_mode_schema_options(&turn_context.config);
    let mut enabled_tools = collect_code_mode_exec_prompt_tool_definitions(
        exec_prompt_tool_specs.iter().map(Arc::as_ref),
        schema_options,
    );
    let model_messages = ResolvedModelMessages::from_model(model_info);
    indirect_prefixes.apply_exec_prompt(&mut enabled_tools, &mut namespace_descriptions);
    enabled_tools
        .sort_by(|left, right| compare_code_mode_tools(left, right, &namespace_descriptions));
    let image_detail_visibility =
        if unified_image_budget_enabled(&turn_context.config.features, model_info) {
            codex_code_mode::ImageDetailVisibility::Hidden
        } else {
            codex_code_mode::ImageDetailVisibility::Visible
        };
    let features = &turn_context.config.features;
    let incremental_exec_enabled = model_info.use_responses_lite
        && features.enabled(Feature::IncrementalTools)
        && features.enabled(Feature::IncrementalExecTools)
        && tool_mode == ToolMode::CodeModeOnly;
    let catalog_format = if model_info
        .code_mode_all_tools_schema
        .unwrap_or_else(|| features.enabled(Feature::CodeModeAllToolsSchema))
    {
        codex_code_mode::ToolCatalogFormat::Structured
    } else {
        codex_code_mode::ToolCatalogFormat::Legacy
    };
    let (exec_description, exec_definitions) =
        codex_code_mode::build_exec_tool_description_and_definitions(
            &enabled_tools,
            /*_deferred_tools*/ &[],
            &namespace_descriptions,
            turn_context.config.code_mode.default_exec_yield_time_ms,
            tool_mode == ToolMode::CodeModeOnly,
            image_detail_visibility,
            deferred_tool_discovery,
            incremental_exec_enabled,
            catalog_format,
            schema_options.composition,
            model_messages.code_mode(),
        );
    let exec_definitions = incremental_exec_enabled.then(|| Arc::new(exec_definitions));
    let execute_handler = CodeModeExecuteHandler::new(
        create_code_mode_tool(exec_description),
        code_mode_nested_tool_specs,
        catalog_format,
    );

    registry.prepend_trusted(Arc::new(CodeModeWaitHandler::new(
        model_messages.code_mode_wait_description_override(),
        model_messages.code_mode_wait_parameters_override(),
    )));
    registry.prepend_trusted(Arc::new(execute_handler));

    (code_mode_tool_names, exec_definitions)
}

#[instrument(level = "trace", skip_all, fields(tool_spec_count = specs.len()))]
fn merge_into_namespaces(specs: Vec<ToolSpec>, mcp_namespaces: &HashSet<&str>) -> Vec<ToolSpec> {
    let mut merged_specs = Vec::with_capacity(specs.len());
    let mut namespace_indices = BTreeMap::<String, usize>::new();
    for spec in specs {
        match spec {
            ToolSpec::Namespace(mut namespace) => {
                if let Some(index) = namespace_indices.get(&namespace.name).copied() {
                    let ToolSpec::Namespace(existing_namespace) = &mut merged_specs[index] else {
                        unreachable!("namespace index must point to a namespace spec");
                    };
                    if existing_namespace.description.trim().is_empty()
                        && !namespace.description.trim().is_empty()
                    {
                        existing_namespace.description = namespace.description;
                    }
                    existing_namespace.tools.append(&mut namespace.tools);
                    continue;
                }

                namespace_indices.insert(namespace.name.clone(), merged_specs.len());
                merged_specs.push(ToolSpec::Namespace(namespace));
            }
            spec => merged_specs.push(spec),
        }
    }

    for spec in &mut merged_specs {
        let ToolSpec::Namespace(namespace) = spec else {
            continue;
        };

        namespace.tools.sort_by(|left, right| {
            let left_name = match left {
                ResponsesApiNamespaceTool::Function(tool) => &tool.name,
                ResponsesApiNamespaceTool::Custom(tool) => &tool.name,
            };
            let right_name = match right {
                ResponsesApiNamespaceTool::Function(tool) => &tool.name,
                ResponsesApiNamespaceTool::Custom(tool) => &tool.name,
            };
            left_name.cmp(right_name)
        });

        // Native tools resolve their own defaults, including intentional empty descriptions.
        if namespace.description.trim().is_empty()
            && mcp_namespaces.contains(namespace.name.as_str())
        {
            namespace.description = default_namespace_description(&namespace.name);
        }
    }

    merged_specs
}

fn code_mode_namespace_descriptions(
    specs: &[Arc<ToolSpec>],
) -> BTreeMap<String, codex_code_mode::ToolNamespaceDescription> {
    let mut namespace_descriptions = BTreeMap::new();
    for spec in specs {
        let ToolSpec::Namespace(namespace) = spec.as_ref() else {
            continue;
        };

        let entry = namespace_descriptions
            .entry(namespace.name.clone())
            .or_insert_with(|| codex_code_mode::ToolNamespaceDescription {
                name: namespace.name.clone(),
                description: namespace.description.clone(),
            });
        if entry.description.trim().is_empty() && !namespace.description.trim().is_empty() {
            entry.description = namespace.description.clone();
        }
    }
    namespace_descriptions
}

#[instrument(level = "trace", skip_all)]
fn add_core_tool_sources(context: &CoreToolPlanContext<'_>, registry: &mut ToolRegistry) {
    // This lookup reads session metadata without using the sandbox. The tool
    // allowlist still applies, even when all other core tools are blocked.
    let config = &context.turn_context.config;
    let id_only_context = tool_environment_mode(context.environments).has_environment()
        && config.include_environment_context
        && context.model_info.defer_environment_context;
    if id_only_context {
        registry.add(EnvironmentInfoHandler);
    }

    // The startup ceiling applies to the thread and every selected environment.
    if context.tool_policy.require_managed_sandbox
        && (!matches!(
            context.turn_context.permission_profile(),
            PermissionProfile::Managed { .. }
        ) || context.environments.turn_environments().any(|environment| {
            !matches!(
                environment.permission_profile(),
                PermissionProfile::Managed { .. }
            )
        }))
    {
        return;
    }

    add_shell_tools(context, registry);
    add_mcp_resource_tools(context, registry);
    add_core_utility_tools(context, registry, id_only_context);
    add_collaboration_tools(context, registry);
}

fn suppress_native_search(turn: &TurnContext, apps_enabled: bool) -> bool {
    turn.config.use_search_mcp == Some(true)
        && apps_enabled
        && turn
            .config
            .features
            .required_value(Feature::StandaloneWebSearch)
            != Some(true)
}

fn standalone_web_search_enabled(turn_context: &TurnContext, model_info: &ModelInfo) -> bool {
    turn_context.provider.capabilities().web_search
        && (model_info.use_responses_lite
            || turn_context
                .config
                .features
                .get()
                .enabled(Feature::StandaloneWebSearch))
}

fn tool_environment_mode(environments: &TurnEnvironmentSnapshot) -> ToolEnvironmentMode {
    // Keep environment selectors stable as selected attachments change readiness.
    ToolEnvironmentMode::from_count(environments.registrations().len())
}

fn should_include_windows_shell_guidance(environments: &TurnEnvironmentSnapshot) -> bool {
    // TODO(anp): Give shell guidance per environment without changing the tool declaration.
    let mut environments = environments.turn_environments();
    let Some(environment) = environments.next() else {
        return false;
    };
    let executor_platform_os = if environments.next().is_none() {
        environment.executor_platform_os.as_deref()
    } else {
        None
    };

    // One tool schema can target any ready environment. Multi-environment turns and legacy
    // executors without platform OS information preserve the host-derived guidance.
    match executor_platform_os {
        Some(platform_os) => platform_os == "windows",
        None => cfg!(windows),
    }
}

#[instrument(level = "trace", skip_all)]
fn add_shell_tools(context: &CoreToolPlanContext<'_>, registry: &mut ToolRegistry) {
    let turn_context = context.turn_context;
    let features = turn_context.config.features.get();
    if !features.enabled(Feature::ShellTool)
        || matches!(context.model_info.shell_type, ConfigShellToolType::Disabled)
    {
        return;
    }

    if context.tool_policy.require_unified_exec && !features.enabled(Feature::UnifiedExec) {
        return;
    }
    let exec_permission_approvals_enabled = features.enabled(Feature::ExecPermissionApprovals)
        && context.tool_policy.expose_additional_permissions;
    let options = ExecCommandHandlerOptions {
        allow_tty: features.enabled(Feature::UnifiedExecTty),
        exec_permission_approvals_enabled,
        environment_id_description: context.executor_environment_id_description(),
        include_windows_shell_guidance: should_include_windows_shell_guidance(context.environments),
        has_powershell: context.environments.turn_environments().any(|environment| {
            environment
                .shell
                .as_ref()
                .is_some_and(|shell| shell.shell_type == crate::shell::ShellType::PowerShell)
        }),
    };
    if features.enabled(Feature::UnifiedExec) {
        registry.add(ExecCommandHandler::new(options));
        registry.add(WriteStdinHandler);
    } else {
        // Managed requirements are the only configuration path that can keep
        // unified exec disabled. Preserve command execution without exposing a
        // resumable process or write_stdin authority prohibited by policy.
        registry.add(ExecCommandHandler::one_shot(options));
    }
}

#[instrument(level = "trace", skip_all)]
fn add_mcp_resource_tools(context: &CoreToolPlanContext<'_>, registry: &mut ToolRegistry) {
    if context.mcp.has_servers()
        || effective_tool_mode(context.turn_context, context.model_info) == ToolMode::CodeModeOnly
    {
        let messages = ResolvedModelMessages::from_model(context.model_info).mcp_resources();
        let include_environment_id = context.mcp.config().mcp_server_catalog.exposure()
            == codex_mcp::McpServerExposure::EnvironmentQualified;
        let namespace = if context
            .model_info
            .experimental_supported_tools
            .iter()
            .any(|tool| tool == DEFERRED_MCP_RESOURCE_TOOLS)
            && !context
                .mcp
                .tools()
                .iter()
                .any(|tool| tool.callable_namespace == MCP_RESOURCE_NAMESPACE)
        {
            McpResourceToolNamespace::McpUtils
        } else {
            McpResourceToolNamespace::Functions
        };
        let handlers: [Arc<dyn CoreToolRuntime>; 3] = [
            Arc::new(ListMcpResourcesHandler::new(
                namespace,
                messages.and_then(|messages| messages.list_mcp_resources.as_ref()),
                include_environment_id,
            )),
            Arc::new(ListMcpResourceTemplatesHandler::new(
                namespace,
                messages.and_then(|messages| messages.list_mcp_resource_templates.as_ref()),
                include_environment_id,
            )),
            Arc::new(ReadMcpResourceHandler::new(
                namespace,
                messages.and_then(|messages| messages.read_mcp_resource.as_ref()),
                include_environment_id,
                context
                    .turn_context
                    .config
                    .features
                    .enabled(Feature::AppsResourceLinks)
                    && context
                        .mcp
                        .config()
                        .mcp_server_catalog
                        .server_by_name(CODEX_APPS_MCP_SERVER_NAME)
                        .is_some(),
            )),
        ];
        for handler in handlers {
            let exposure = match namespace {
                McpResourceToolNamespace::Functions => ToolExposure::Direct,
                McpResourceToolNamespace::McpUtils => {
                    context.exposure_when_discoverable(registry, &handler.tool_name())
                }
            };
            registry.register_trusted_with_exposure(handler, exposure);
        }
    }
}

#[instrument(level = "trace", skip_all)]
fn add_core_utility_tools(
    context: &CoreToolPlanContext<'_>,
    registry: &mut ToolRegistry,
    id_only_context: bool,
) {
    let turn_context = context.turn_context;
    let features = turn_context.config.features.get();
    let environment_mode = tool_environment_mode(context.environments);
    let model_messages = ResolvedModelMessages::from_model(context.model_info);

    if turn_context.config.update_plan_enabled {
        registry.add(PlanHandler);
    }

    if features.enabled(Feature::DeferredExecutor) {
        registry.add(WaitForEnvironmentHandler::new(
            context.wait_for_environment_tool_config.map(Arc::as_ref),
            id_only_context,
            context.environments.status_mode,
        ));
    }

    if turn_context.config.experimental_request_user_input_enabled {
        let handler = RequestUserInputHandler {
            available_modes: request_user_input_available_modes(features),
        };
        let exposure = context.exposure_when_discoverable(registry, &handler.tool_name());
        registry.add_with_exposure(handler, exposure);
    }

    let catalog_uses_message_user = context.model_info.deferred_message_user_tools;
    let message_namespace = if catalog_uses_message_user {
        AsyncUserToolNamespace::MessageUser
    } else {
        AsyncUserToolNamespace::Functions
    };
    let can_defer_user_messages = catalog_uses_message_user
        && features.enabled(Feature::DeferAsyncUserMessaging)
        && context.can_defer_tools;
    let model_only_message_exposure = if can_defer_user_messages {
        ToolExposure::DeferredModelOnly
    } else {
        ToolExposure::DirectModelOnly
    };
    if turn_context.config.experimental_request_user_input_enabled
        && !turn_context.root_capabilities_restricted
        && context
            .model_info
            .experimental_supported_tools
            .iter()
            // Older catalogs use send_user_message_async for structured questions.
            .any(|tool| {
                matches!(
                    tool.as_str(),
                    "request_user_input_async" | "send_user_message_async"
                )
            })
    {
        registry.add_with_exposure(
            RequestUserInputAsyncHandler {
                namespace: message_namespace,
                description: model_messages
                    .request_user_input_async_description()
                    .to_string(),
                parameters: model_messages
                    .request_user_input_async_parameters_override()
                    .map(str::to_owned),
            },
            model_only_message_exposure,
        );
    }

    let root_messages = !turn_context.root_capabilities_restricted
        && (features.enabled(Feature::SendMessageToUserAsync)
            || context
                .model_info
                .experimental_supported_tools
                .iter()
                .any(|tool| tool == "send_message_to_user_async"));
    let subagent_messages = features.subagent_async_messages_enabled
        && turn_context.session_source.parent_thread_id().is_some();
    if root_messages || subagent_messages {
        let exposure = match (
            can_defer_user_messages,
            features.async_messages_in_code_mode,
        ) {
            (true, true) => ToolExposure::Deferred,
            (false, true) => ToolExposure::Direct,
            (_, false) => model_only_message_exposure,
        };
        registry.add_with_exposure(
            SendMessageToUserAsyncHandler::new(
                message_namespace,
                model_messages.send_message_to_user_async(),
            ),
            exposure,
        );
    }

    if features.enabled(Feature::AdditionalContextGetter)
        && !crate::guardian::is_basic_session_source(&turn_context.session_source)
    {
        let code_mode = GetAdditionalContext::CodeMode;
        let exposure = context.exposure_when_discoverable(registry, &code_mode.tool_name());
        let handler = if exposure == ToolExposure::Deferred {
            code_mode
        } else {
            GetAdditionalContext::NativeSearch
        };
        let exposure =
            tool_exposure_with_namespace_override(turn_context, handler.tool_name(), exposure);
        if exposure.is_deferred() {
            registry.add_with_exposure(handler, exposure);
        }
    }

    if features.enabled(Feature::RequestPermissionsTool) {
        let handler = RequestPermissionsHandler {
            per_environment_context: features.enabled(Feature::PerEnvironmentContext),
        };
        let exposure = context.exposure_when_discoverable(registry, &handler.tool_name());
        registry.add_with_exposure(handler, exposure);
    }

    let code_mode = &turn_context.config.code_mode;
    if features.enabled(Feature::ConfigTools)
        && !turn_context.root_capabilities_restricted
        && !code_mode
            .excluded_tool_namespaces
            .iter()
            .chain(&code_mode.direct_only_tool_namespaces)
            .any(|name| name == ConfigTool::NAMESPACE)
        && matches!(
            effective_tool_mode(turn_context, context.model_info),
            ToolMode::CodeMode | ToolMode::CodeModeOnly
        )
    {
        registry.add_with_exposure(ConfigTool::List, ToolExposure::Deferred);
        if turn_context.supports_elicitation() {
            registry.add_with_exposure(ConfigTool::Update, ToolExposure::Deferred);
        }
    }

    if features.enabled(Feature::TokenBudget) {
        let messages = model_messages.context_management();
        registry.add_with_exposure(
            NewContextWindowHandler::new(
                messages.and_then(|messages| messages.new_context.as_ref()),
            ),
            ToolExposure::DirectModelOnly,
        );
        registry.add(GetContextRemainingHandler::new(
            messages.and_then(|messages| messages.get_context_remaining.as_ref()),
        ));
    }

    let current_time_reminder_enabled = features.enabled(Feature::CurrentTimeReminder);
    let model_has_clock = context
        .model_info
        .experimental_supported_tools
        .iter()
        .any(|tool| tool == "clock");
    if current_time_reminder_enabled || model_has_clock {
        let handler = CurrentTimeHandler;
        let mode = effective_tool_mode(turn_context, context.model_info);
        let exposure = if features.enabled(Feature::DeferCurrentTimeTool)
            && exec_enabled(mode, registry)
            && !is_excluded_from_code_mode(turn_context, &handler.tool_name())
        {
            ToolExposure::Deferred
        } else {
            ToolExposure::Direct
        };
        registry.add_with_exposure(handler, exposure);
    }
    if features.enabled(Feature::SleepTool)
        && match turn_context.config.sleep_tool_mode {
            SleepToolMode::AlwaysOn => true,
            SleepToolMode::ModelDriven => {
                if current_time_reminder_enabled {
                    turn_context
                        .config
                        .current_time_reminder
                        .as_ref()
                        .is_some_and(|config| config.sleep_tool)
                } else {
                    model_has_clock
                }
            }
        }
    {
        registry.add(SleepHandler);
    }

    if turn_context.supports_elicitation()
        && tool_suggest_enabled(turn_context)
        && let Some(candidates) = context
            .tool_suggest_candidates
            .filter(|candidates| !candidates.tools.is_empty())
    {
        if candidates.presentation == crate::tools::router::ToolSuggestPresentation::ListTool {
            registry.add(ListAvailablePluginsToInstallHandler::new(
                collect_request_plugin_install_entries(&candidates.tools),
            ));
        }
        registry.add(RequestPluginInstallHandler::new(
            candidates.tools.clone(),
            candidates.presentation,
        ));
    }

    if context.model_info.apply_patch_tool_type.is_some() {
        let include_environment_id = matches!(environment_mode, ToolEnvironmentMode::Multiple);
        registry.add(ApplyPatchHandler::new(include_environment_id));
    }

    if context
        .model_info
        .experimental_supported_tools
        .iter()
        .any(|tool| tool == "test_sync_tool")
    {
        registry.add(TestSyncHandler);
    }

    if features.enabled(Feature::ViewImage) {
        registry.add(ViewImageHandler::new(ViewImageToolOptions {
            can_request_original_image_detail: can_request_original_image_detail(
                context.model_info,
            ),
            unified_image_budget: unified_image_budget_enabled(
                &turn_context.config.features,
                context.model_info,
            ),
            environment_id_description: context.executor_environment_id_description(),
        }));
    }
}

#[instrument(level = "trace", skip_all)]
fn add_collaboration_tools(context: &CoreToolPlanContext<'_>, registry: &mut ToolRegistry) {
    let turn_context = context.turn_context;
    let native_tools = collab_tools_enabled(turn_context, context.model_info);
    let can_spawn_v2 = multi_agent_v2_enabled(turn_context)
        && model_allows_delegation(turn_context, context.model_info);
    if native_tools || can_spawn_v2 {
        let lookup_enabled = turn_context
            .config
            .features
            .enabled(Feature::ModelCatalogLookup);
        let expose_service_tier = turn_context
            .config
            .multi_agent_v2
            .expose_spawn_agent_service_tier;
        let hide_model_catalog_in_context = turn_context
            .config
            .features
            .enabled(Feature::HideModelCatalogInContext);
        if multi_agent_v2_enabled(turn_context) {
            let model_messages = ResolvedModelMessages::from_model(context.model_info);
            let v3 = turn_context.multi_agent_version == MultiAgentVersion::V3;
            let disable_direct_message = turn_context.config.multi_agent_v2.disable_direct_message;
            // The catalog's V2 descriptions promise automatic results and queue-only messages.
            // V3 shares argument schemas, but selects descriptions for its own delivery rules.
            let description = |tool_name| {
                let catalog = model_messages.multi_agent_tool_description_override(tool_name);
                if !v3
                    || (context.model_info.multi_agent_version == Some(MultiAgentVersion::V3)
                        && catalog.is_some())
                {
                    return catalog;
                }
                match tool_name {
                    "spawn_agent" if disable_direct_message => Some(
                        "Spawn a worker. Its canonical path is your path followed by its task name. Subscribe to a channel and tell the worker to post results there. Use fork_turns to choose how much history it inherits.",
                    ),
                    "wait_agent" if disable_direct_message => Some(
                        "Wait for a notification, new user input or timeout. Read the agreed channel for worker results.",
                    ),
                    "stop_agent" if disable_direct_message && catalog.is_none() => Some(
                        "Stop a worker's current turn and release its slot. Before stopping yourself, post your result and include your parent in agents_to_notify. A failed post in the same batch or pending input keeps your turn running. Posts do not resume stopped workers.",
                    ),
                    "spawn_agent" => Some(
                        "Spawn a worker to handle the specified task. Its canonical path is your path followed by its task name. Workers report results using send_message. Use fork_turns to choose how much history they inherit.",
                    ),
                    "send_message" => Some(
                        "Send a message to an agent. An idle worker starts a new turn in its existing conversation. Messages to /root follow its wake policy.",
                    ),
                    "wait_agent" => Some(
                        "Wait for a message or a failure notification. The wait also ends on new user input or timeout. Reports which event ended the wait. Workers send their results with send_message.",
                    ),
                    _ => catalog,
                }
            };
            let tools_in_code_mode = context
                .model_info
                .multi_agent_tools_in_code_mode
                .unwrap_or(!turn_context.config.multi_agent_v2.non_code_mode_only);
            let exposure = if tools_in_code_mode {
                ToolExposure::Direct
            } else {
                ToolExposure::DirectModelOnly
            };
            let tool_namespace = turn_context.config.multi_agent_v2.tool_namespace.as_deref();
            let native_review = if turn_context
                .config
                .guardian_native_multi_agent_history_enabled()
            {
                NativeReview::Required
            } else {
                NativeReview::Disabled
            };
            if can_spawn_v2 {
                let spawn_allowed = if native_tools {
                    context.tool_policy.allows(&ToolName::new(
                        tool_namespace.map(str::to_owned),
                        "spawn_agent",
                    ))
                } else {
                    context.mcp.tools().iter().any(|tool| {
                        tool.tool.name == "spawn_agent"
                            && context.tool_policy.allows(&tool.canonical_tool_name())
                    })
                };
                if lookup_enabled
                    && turn_context
                        .config
                        .multi_agent_v2
                        .expose_spawn_agent_model_overrides
                    && spawn_allowed
                {
                    registry.add_with_exposure(ListAgentModelsHandler, exposure);
                }
                // Hosted spawns share the model catalog but supply their own agent tools.
                if !native_tools {
                    return;
                }
                let agent_type_description =
                    agent_type_description(turn_context, context.default_agent_type_description);
                let hide_spawn_agent_metadata =
                    turn_context.config.multi_agent_v2.hide_spawn_agent_metadata;
                let spawn = multi_agent_v2_handler(
                    SpawnAgentHandlerV2::new(
                        SpawnAgentToolOptions {
                            available_models: turn_context.available_models.clone(),
                            expose_service_tier,
                            expose_environment_ids: turn_context
                                .config
                                .multi_agent_v2
                                .expose_spawn_agent_environment_ids,
                            multi_agent_version: turn_context.multi_agent_version,
                            hide_model_catalog_in_context,
                            model_catalog_in_context: turn_context
                                .config
                                .features
                                .enabled(Feature::ModelCatalogInContext),
                            agent_type_description,
                            expose_agent_type: !turn_context.config.agent_roles.is_empty(),
                            hide_agent_type_model_reasoning: hide_spawn_agent_metadata,
                            expose_spawn_agent_model_overrides: turn_context
                                .config
                                .multi_agent_v2
                                .expose_spawn_agent_model_overrides,
                            usage_hint_text: turn_context
                                .config
                                .multi_agent_v2
                                .usage_hint_text
                                .clone(),
                        },
                        description("spawn_agent").map(str::to_owned),
                    ),
                    tool_namespace,
                    // Spawn composes the selected description with inheritance and usage guidance.
                    /*description_override*/
                    None,
                    model_messages.multi_agent_tool_parameters_override("spawn_agent"),
                );
                registry.register_trusted_with_native_review(spawn, exposure, native_review);
            }
            if !disable_direct_message {
                registry.register_trusted_with_native_review(
                    multi_agent_v2_handler(
                        SendMessageHandlerV2,
                        tool_namespace,
                        description("send_message").or_else(|| {
                            turn_context.config.features.enabled(Feature::WakeOnAgentMessages).then_some(
                                "Send a message to an existing agent. The message is delivered promptly and can wake an idle root if configured. Use followup_task to start a turn on an idle worker.",
                            )
                        }),
                        model_messages.multi_agent_tool_parameters_override("send_message"),
                    ),
                    exposure,
                    native_review,
                );
                if !v3 {
                    registry.register_trusted_with_native_review(
                        multi_agent_v2_handler(
                            FollowupTaskHandlerV2,
                            tool_namespace,
                            model_messages.multi_agent_tool_description_override("followup_task"),
                            model_messages.multi_agent_tool_parameters_override("followup_task"),
                        ),
                        exposure,
                        native_review,
                    );
                }
            }
            if turn_context.config.multi_agent_v2.wait_agent_enabled {
                registry.register_trusted_with_exposure(
                    multi_agent_v2_handler(
                        WaitAgentHandlerV2::new(context.wait_agent_timeouts),
                        tool_namespace,
                        description("wait_agent"),
                        model_messages.multi_agent_tool_parameters_override("wait_agent"),
                    ),
                    exposure,
                );
            }
            let stop = if v3 {
                StopAgentHandler
            } else {
                InterruptAgentHandler
            };
            registry.register_trusted_with_native_review(
                multi_agent_v2_handler(
                    stop,
                    tool_namespace,
                    description(stop.name()),
                    model_messages.multi_agent_tool_parameters_override(stop.name()),
                ),
                exposure,
                native_review,
            );
            registry.register_trusted_with_exposure(
                multi_agent_v2_handler(
                    ListAgentsHandlerV2,
                    tool_namespace,
                    model_messages.multi_agent_tool_description_override("list_agents"),
                    model_messages.multi_agent_tool_parameters_override("list_agents"),
                ),
                exposure,
            );
        } else {
            let agent_type_description =
                agent_type_description(turn_context, context.default_agent_type_description);
            let exposure = if context.can_defer_tools {
                ToolExposure::Deferred
            } else {
                ToolExposure::Direct
            };
            if lookup_enabled
                && context.tool_policy.allows(&ToolName::namespaced(
                    MULTI_AGENT_V1_NAMESPACE,
                    "spawn_agent",
                ))
            {
                registry.add(ListAgentModelsHandler);
            }
            registry.add_with_exposure(
                SpawnAgentHandler::new(SpawnAgentToolOptions {
                    available_models: turn_context.available_models.clone(),
                    multi_agent_version: turn_context.multi_agent_version,
                    hide_model_catalog_in_context,
                    model_catalog_in_context: turn_context
                        .config
                        .features
                        .enabled(Feature::ModelCatalogInContext),
                    agent_type_description,
                    expose_agent_type: !turn_context.config.agent_roles.is_empty(),
                    hide_agent_type_model_reasoning: false,
                    expose_spawn_agent_model_overrides: true,
                    expose_environment_ids: false,
                    expose_service_tier,
                    usage_hint_text: turn_context.config.multi_agent_v2.usage_hint_text.clone(),
                }),
                exposure,
            );
            registry.add_with_exposure(SendInputHandler, exposure);
            registry.add_with_exposure(ResumeAgentHandler, exposure);
            registry
                .add_with_exposure(WaitAgentHandler::new(context.wait_agent_timeouts), exposure);
            registry.add_with_exposure(CloseAgentHandler, exposure);
        }
    }
}

#[instrument(level = "trace", skip_all, fields(dynamic_tool_count = dynamic_tools.len()))]
fn append_dynamic_tool_runtimes(dynamic_tools: &[DynamicToolSpec], registry: &mut ToolRegistry) {
    for spec in dynamic_tools {
        match spec {
            DynamicToolSpec::Function(tool) => {
                let Some(handler) = DynamicToolHandler::new(tool) else {
                    tracing::error!(
                        "Failed to convert dynamic tool {:?} to OpenAI tool",
                        tool.name
                    );
                    continue;
                };
                registry.register_external(Arc::new(handler));
            }
            DynamicToolSpec::Namespace(namespace) => {
                for tool in &namespace.tools {
                    let DynamicToolNamespaceTool::Function(tool) = tool;
                    let Some(handler) = DynamicToolHandler::new_in_namespace(namespace, tool)
                    else {
                        tracing::error!(
                            "Failed to convert dynamic tool {:?}.{:?} to OpenAI tool",
                            namespace.name,
                            tool.name
                        );
                        continue;
                    };
                    registry.register_external(Arc::new(handler));
                }
            }
        }
    }
}

#[instrument(level = "trace", skip_all)]
fn append_tool_search_executor(
    turn_context: &TurnContext,
    registry: &mut ToolRegistry,
    tool_search_handler_cache: &ToolSearchHandlerCache,
    exposure: ToolExposure,
) {
    let source_listing = if turn_context
        .config
        .features
        .enabled(Feature::DeferredToolWorldState)
    {
        ToolSearchSourceListing::Omit
    } else {
        ToolSearchSourceListing::Include
    };
    let handler = tool_search_handler_cache.get_or_build(registry, source_listing);
    registry.register_trusted_with_exposure(handler, exposure);
}

fn append_extension_tool_executors(
    turn_context: &TurnContext,
    model_info: &ModelInfo,
    suppress_native: bool,
    executors: impl IntoIterator<Item = Arc<dyn ToolExecutor>>,
    registry: &mut ToolRegistry,
) -> Option<ToolName> {
    let standalone_web_search_enabled =
        !suppress_native && standalone_web_search_enabled(turn_context, model_info);
    let web_search_mode_on = turn_context.config.web_search_mode.value() != WebSearchMode::Disabled;
    let mut standalone_web_search_tool = None;

    for executor in executors {
        let tool_name = executor.tool_name();
        let is_standalone_web_search = tool_name == ToolName::namespaced("web", "run");
        if is_standalone_web_search && (!standalone_web_search_enabled || !web_search_mode_on) {
            continue;
        }
        if tool_name == ToolName::namespaced(ImageGenerationSettings::NAMESPACE, IMAGEGEN_TOOL_NAME)
            && !image_generation_available(turn_context, model_info)
        {
            continue;
        }
        let runtime = Arc::new(ExtensionToolAdapter::new(executor));
        if registry.register_external(runtime) && is_standalone_web_search {
            standalone_web_search_tool = Some(tool_name);
        }
    }

    standalone_web_search_tool
}

fn compare_code_mode_tools(
    left: &codex_code_mode::ToolDefinition,
    right: &codex_code_mode::ToolDefinition,
    namespace_descriptions: &BTreeMap<String, codex_code_mode::ToolNamespaceDescription>,
) -> std::cmp::Ordering {
    let left_namespace = code_mode_namespace_name(left, namespace_descriptions);
    let right_namespace = code_mode_namespace_name(right, namespace_descriptions);

    left_namespace
        .cmp(&right_namespace)
        .then_with(|| left.tool_name.name.cmp(&right.tool_name.name))
        .then_with(|| left.name.cmp(&right.name))
}

fn code_mode_namespace_name<'a>(
    tool: &codex_code_mode::ToolDefinition,
    namespace_descriptions: &'a BTreeMap<String, codex_code_mode::ToolNamespaceDescription>,
) -> Option<&'a str> {
    tool.tool_name
        .namespace
        .as_ref()
        .and_then(|namespace| namespace_descriptions.get(namespace))
        .map(|namespace_description| namespace_description.name.as_str())
}

#[cfg(test)]
#[path = "spec_plan_tests.rs"]
pub(super) mod tests;
