use crate::function_tool::FunctionCallError;
use crate::responses_metadata::TurnToolNamespacesInfo;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
#[cfg(test)]
use crate::session::turn_context::TurnContext;
use crate::tools::context::SharedTurnDiffTracker;
use crate::tools::context::ToolCallState;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
#[cfg(test)]
use crate::tools::handlers::ToolSearchHandlerCache;
use crate::tools::handlers::list_agent_models::LIST_AGENT_MODELS_TOOL_NAME;
use crate::tools::handlers::mcp_resource_spec::mcp_resource_tool_namespace;
use crate::tools::handlers::request_tool_namespace;
use crate::tools::registry::AnyToolResult;
use crate::tools::registry::NativeReview;
use crate::tools::registry::RegisteredTool;
use crate::tools::registry::ToolArgumentDiffConsumer;
use crate::tools::registry::ToolExposure;
use crate::tools::registry::ToolRegistry;
#[cfg(test)]
use crate::tools::spec_plan::finalize_tool_router;
use crate::tools::spec_plan::is_hidden_by_code_mode_only;
use crate::tools::spec_plan::is_native_agent_tool;
use codex_otel::SessionTelemetry;
use codex_otel::TOOL_REGISTRATIONS_METRIC;
use codex_otel::TOOL_REGISTRATIONS_METRIC_BUCKETS;
use codex_protocol::models::ResponseItem;
use codex_protocol::models::SearchToolCallParams;
#[cfg(test)]
use codex_protocol::openai_models::ModelInfo;
use codex_protocol::openai_models::ToolMode;
use codex_tool_call_id::ToolCallId;
use codex_tools::DiscoverableTool;
use codex_tools::ResponsesApiNamespaceTool;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use tracing::instrument;

pub use crate::tools::context::ToolCallSource;

const EXPOSURE_DIRECT: &str = "direct";
const EXPOSURE_DIRECT_MODEL_ONLY: &str = "direct_model_only";
const EXPOSURE_DEFERRED: &str = "deferred";
const EXPOSURE_DEFERRED_MODEL_ONLY: &str = "deferred_model_only";
const EXPOSURE_CODE_MODE_ONLY: &str = "code_mode_only";
const EXPOSURE_HIDDEN: &str = "hidden";

#[derive(Clone, PartialEq)]
pub struct ToolCall {
    pub tool_name: ToolName,
    pub call_id: ToolCallId,
    pub payload: ToolPayload,
    pub encrypted_function_args: Option<Vec<String>>,
    /// Original function call, retained only for tools that opt into native review.
    pub native_call: Option<Arc<ResponseItem>>,
}

// The original call can contain credentials, plaintext messages, or replay ciphertext.
impl std::fmt::Debug for ToolCall {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ToolCall")
            .field("tool_name", &self.tool_name)
            .field("call_id", &self.call_id)
            .finish_non_exhaustive()
    }
}

impl ToolCall {
    pub(crate) fn direct_source(&self) -> ToolCallSource {
        if self.tool_name.namespace.as_deref() == Some("collaboration")
            && matches!(
                self.tool_name.name.as_str(),
                "spawn_agent" | "send_message" | "followup_task"
            )
            && self
                .encrypted_function_args
                .as_ref()
                .is_some_and(Vec::is_empty)
        {
            ToolCallSource::DirectPlaintextMessage
        } else {
            ToolCallSource::Direct
        }
    }
}

pub(crate) fn tool_log_payload<'a>(
    payload: &'a ToolPayload,
    source: &ToolCallSource,
) -> Cow<'a, str> {
    if matches!(source, ToolCallSource::DirectPlaintextMessage) {
        return Cow::Borrowed("[plaintext arguments]");
    }
    payload.log_payload()
}

/// One finalized tool plan: its advertised surfaces and matching executable runtimes.
pub struct ToolRouter {
    registry: ToolRegistry,
    model_visible_specs: Arc<[ToolSpec]>,
    tool_mode: ToolMode,
    code_mode_tool_names: BTreeMap<String, ToolName>,
    exec_definitions: Option<Arc<codex_code_mode::ExecDefinitions>>,
    tool_namespaces_info: Option<TurnToolNamespacesInfo>,
    can_manage_children: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ToolSuggestPresentation {
    ListTool,
    RecommendationContext,
}

#[derive(Clone, Debug)]
pub(crate) struct ToolSuggestCandidates {
    pub(crate) tools: Vec<DiscoverableTool>,
    pub(crate) presentation: ToolSuggestPresentation,
}

impl ToolRouter {
    #[cfg(test)]
    pub(crate) fn from_registry(
        turn_context: &TurnContext,
        model_info: &ModelInfo,
        registry: ToolRegistry,
        hosted_specs: Vec<ToolSpec>,
        tool_search_handler_cache: &ToolSearchHandlerCache,
    ) -> Self {
        finalize_tool_router(
            turn_context,
            model_info,
            registry,
            hosted_specs,
            tool_search_handler_cache,
        )
        .expect("test tool registry should not contain duplicate tools")
    }

    pub(crate) fn from_parts(
        registry: ToolRegistry,
        model_visible_specs: Vec<ToolSpec>,
        tool_mode: ToolMode,
        code_mode_tool_names: BTreeMap<String, ToolName>,
        exec_definitions: Option<Arc<codex_code_mode::ExecDefinitions>>,
        tool_namespaces_info: Option<TurnToolNamespacesInfo>,
        child_management_tools: &[ToolName],
    ) -> Self {
        let mut router = Self {
            registry,
            model_visible_specs: model_visible_specs.into(),
            tool_mode,
            code_mode_tool_names,
            exec_definitions,
            tool_namespaces_info,
            can_manage_children: false,
        };
        router.can_manage_children = !child_management_tools.is_empty()
            && child_management_tools
                .iter()
                .all(|name| router.exposes_tool(name));
        router
    }

    pub(crate) fn model_visible_specs(&self) -> Arc<[ToolSpec]> {
        Arc::clone(&self.model_visible_specs)
    }

    pub(crate) fn exec_definitions(&self) -> Option<Arc<codex_code_mode::ExecDefinitions>> {
        self.exec_definitions.clone()
    }

    pub(crate) fn tool_mode(&self) -> ToolMode {
        self.tool_mode
    }

    /// Code Mode still needs its dispatcher when the nested tool set is empty.
    pub(crate) fn requires_code_mode_worker(&self) -> bool {
        matches!(self.tool_mode, ToolMode::CodeMode | ToolMode::CodeModeOnly)
    }

    /// The normalized nested identities chosen after exclusions and collisions.
    pub(crate) fn code_mode_tool_names(&self) -> &BTreeMap<String, ToolName> {
        &self.code_mode_tool_names
    }

    /// Optional request inventory for this exact plan, without publishing it to turn state.
    pub(crate) fn tool_namespaces_info(&self) -> Option<&TurnToolNamespacesInfo> {
        self.tool_namespaces_info.as_ref()
    }

    /// Whether the model can both start and interact with a terminal process.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn has_terminal_controls(&self) -> bool {
        self.exposes_tool(&ToolName::plain("exec_command"))
            && self.exposes_tool(&ToolName::plain("write_stdin"))
    }

    /// Whether the configured collaboration backend's child-management tools remain exposed.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn can_manage_children(&self) -> bool {
        self.can_manage_children
    }

    pub(crate) fn exposes_agent_model_lookup(&self) -> bool {
        let name = ToolName::plain(LIST_AGENT_MODELS_TOOL_NAME);
        self.registered_tool(&name)
            .is_some_and(|tool| tool.is_trusted)
            && self.exposes_tool(&name)
    }

    // Answers if the tool plan lets the model invoke the tool directly, through code mode, or deferred tool search.
    pub(crate) fn exposes_tool(&self, name: &ToolName) -> bool {
        let name = name.clone().with_default_namespace();
        if self
            .code_mode_tool_names
            .values()
            .any(|nested| nested.clone().with_default_namespace() == name)
            || self.model_visible_specs.iter().any(|spec| match spec {
                ToolSpec::Function(_) | ToolSpec::Freeform(_) => {
                    name.is_default_namespace() && spec.name() == name.name
                }
                ToolSpec::Namespace(namespace) => {
                    name.namespace.as_deref() == Some(namespace.name.as_str())
                        && namespace.tools.iter().any(|tool| match tool {
                            ResponsesApiNamespaceTool::Function(tool) => tool.name == name.name,
                            ResponsesApiNamespaceTool::Custom(tool) => tool.name == name.name,
                        })
                }
                ToolSpec::ToolSearch { .. } | ToolSpec::WebSearch { .. } => false,
            })
        {
            return true;
        }
        self.model_visible_specs
            .iter()
            .any(|spec| matches!(spec, ToolSpec::ToolSearch { .. }))
            && self.deferred_tools().any(|tool| {
                tool.runtime.tool_name().with_default_namespace() == name
                    && (tool.runtime.immutable_spec().is_some()
                        || tool.runtime.search_info().is_some())
            })
    }

    pub(crate) fn deferred_tools(&self) -> impl Iterator<Item = &RegisteredTool> {
        self.registry
            .entries()
            .filter(|tool| tool.exposure.is_deferred())
    }

    pub(crate) fn deferred_tool_namespaces(&self) -> BTreeMap<String, String> {
        self.registry.deferred_tool_namespaces()
    }

    pub(crate) fn indirect_namespace_prefixes<'a>(
        &self,
        prefixes: Option<&'a codex_protocol::openai_models::IndirectDescriptionPrefixes>,
    ) -> Result<
        codex_tools::IndirectNamespacePrefixes<'a>,
        codex_tools::IndirectNamespacePrefixConflict,
    > {
        self.registry.indirect_namespace_prefixes(prefixes)
    }

    #[cfg(test)]
    pub(crate) fn registered_tool_names_for_test(&self) -> Vec<ToolName> {
        self.registry.tool_names_for_test()
    }

    #[cfg(test)]
    pub(crate) fn tool_exposure_for_test(
        &self,
        name: &ToolName,
    ) -> Option<crate::tools::registry::ToolExposure> {
        self.registry.tool_exposure(name)
    }

    pub(crate) fn create_diff_consumer(
        &self,
        tool_name: &ToolName,
    ) -> Option<Box<dyn ToolArgumentDiffConsumer>> {
        self.registry.create_diff_consumer(tool_name)
    }

    pub fn tool_supports_parallel(&self, call: &ToolCall) -> bool {
        self.registry
            .supports_parallel_tool_calls(&call.tool_name)
            .unwrap_or(false)
    }

    pub(crate) fn registered_tool(&self, tool_name: &ToolName) -> Option<&RegisteredTool> {
        self.registry.registered_tool(tool_name)
    }

    #[instrument(level = "trace", skip_all, err)]
    pub fn build_tool_call(
        &self,
        mut item: ResponseItem,
    ) -> Result<Option<ToolCall>, FunctionCallError> {
        match item {
            ResponseItem::FunctionCall {
                ref name,
                ref namespace,
                ref mut arguments,
                ref mut call_id,
                ref mut encrypted_function_args,
                ..
            } => {
                let mut tool_name =
                    ToolName::new(namespace.clone(), name.clone()).with_default_namespace();
                // A previous model step may have used another namespace for this tool.
                let alternate = if tool_name.is_default_namespace() {
                    request_tool_namespace(name)
                        .or_else(|| mcp_resource_tool_namespace(name))
                        .map(|namespace| ToolName::namespaced(namespace, name))
                } else {
                    mcp_resource_tool_namespace(name)
                        .filter(|namespace| tool_name.namespace.as_deref() == Some(*namespace))
                        .map(|_| ToolName::plain(name).with_default_namespace())
                };
                if let Some(alternate) = alternate
                    && self.registry.registered_tool(&tool_name).is_none()
                    && self
                        .registry
                        .registered_tool(&alternate)
                        .is_some_and(|tool| tool.is_trusted)
                {
                    tool_name = alternate;
                }
                let retain_native_call =
                    self.registry
                        .registered_tool(&tool_name)
                        .is_some_and(|tool| {
                            tool.native_review == NativeReview::Required
                                || tool.runtime.mcp_tool_info().is_some_and(|info| {
                                    codex_tools::has_encrypted_arguments(&info.tool.input_schema)
                                })
                        });
                let (arguments, encrypted_function_args, call_id) = if retain_native_call {
                    (
                        arguments.clone(),
                        encrypted_function_args.clone(),
                        call_id.clone(),
                    )
                } else {
                    (
                        std::mem::take(arguments),
                        encrypted_function_args.take(),
                        std::mem::take(call_id),
                    )
                };
                Ok(Some(ToolCall {
                    tool_name,
                    call_id: call_id.into(),
                    payload: ToolPayload::Function { arguments },
                    encrypted_function_args,
                    native_call: retain_native_call.then(|| Arc::new(item)),
                }))
            }
            ResponseItem::ToolSearchCall {
                call_id: Some(call_id),
                execution,
                arguments,
                ..
            } if execution == "client" => {
                let arguments: SearchToolCallParams =
                    serde_json::from_value(arguments).map_err(|err| {
                        FunctionCallError::RespondToModel(format!(
                            "failed to parse tool_search arguments: {err}"
                        ))
                    })?;
                Ok(Some(ToolCall {
                    tool_name: ToolName::plain("tool_search"),
                    call_id: call_id.into(),
                    payload: ToolPayload::ToolSearch { arguments },
                    encrypted_function_args: None,
                    native_call: None,
                }))
            }
            ResponseItem::ToolSearchCall { .. } => Ok(None),
            ResponseItem::CustomToolCall {
                name,
                namespace,
                input,
                call_id,
                ..
            } => Ok(Some(ToolCall {
                tool_name: ToolName::new(namespace, name).with_default_namespace(),
                call_id: call_id.into(),
                payload: ToolPayload::Custom { input },
                encrypted_function_args: None,
                native_call: None,
            })),
            _ => Ok(None),
        }
    }

    #[allow(dead_code)]
    #[instrument(level = "trace", skip_all, err)]
    pub async fn dispatch_tool_call_with_code_mode_result(
        &self,
        session: Arc<Session>,
        step_context: Arc<StepContext>,
        cancellation_token: CancellationToken,
        tracker: SharedTurnDiffTracker,
        call: ToolCall,
        source: ToolCallSource,
    ) -> Result<AnyToolResult, FunctionCallError> {
        self.dispatch_tool_call_with_code_mode_result_inner(
            session,
            step_context,
            cancellation_token,
            tracker,
            call,
            source,
            /*call_state*/ None,
        )
        .await
    }

    #[instrument(level = "trace", skip_all, err)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn dispatch_tool_call_with_state(
        &self,
        session: Arc<Session>,
        step_context: Arc<StepContext>,
        cancellation_token: CancellationToken,
        tracker: SharedTurnDiffTracker,
        call: ToolCall,
        source: ToolCallSource,
        call_state: Arc<ToolCallState>,
    ) -> Result<AnyToolResult, FunctionCallError> {
        self.dispatch_tool_call_with_code_mode_result_inner(
            session,
            step_context,
            cancellation_token,
            tracker,
            call,
            source,
            Some(call_state),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn dispatch_tool_call_with_code_mode_result_inner(
        &self,
        session: Arc<Session>,
        step_context: Arc<StepContext>,
        cancellation_token: CancellationToken,
        tracker: SharedTurnDiffTracker,
        call: ToolCall,
        source: ToolCallSource,
        call_state: Option<Arc<ToolCallState>>,
    ) -> Result<AnyToolResult, FunctionCallError> {
        let ToolCall {
            tool_name,
            call_id,
            payload,
            native_call,
            ..
        } = call;

        // Only async messages require this dispatch restriction; other tools'
        // exposure remains advertisement policy.
        if self.tool_mode == ToolMode::CodeModeOnly
            && !matches!(source, ToolCallSource::CodeMode { .. })
            && let Some(tool) = self.registered_tool(&tool_name)
            && tool.is_builtin_async_send(&tool_name)
            && is_hidden_by_code_mode_only(self.tool_mode, &tool_name, tool.exposure)
        {
            let tool_name = codex_tools::code_mode_name_for_tool_name(&tool_name);
            return Err(FunctionCallError::RespondToModel(format!(
                "{tool_name} requires code mode"
            )));
        }

        // Observe reports here so a denial before the handler runs also reaches the worker.
        let worker_stop = step_context
            .worker_self_stop
            .as_ref()
            .filter(|_| {
                matches!(tool_name.name.as_str(), "send_message" | "post")
                    && self
                        .registered_tool(&tool_name)
                        .is_some_and(|tool| is_native_agent_tool(tool, &step_context.turn))
            })
            .cloned();
        // Keep the legacy ToolInvocation.turn field tied to the same request state until handlers migrate.
        let turn = Arc::clone(&step_context.turn);
        let invocation = ToolInvocation {
            session,
            turn,
            step_context,
            cancellation_token,
            tracker,
            call_id,
            tool_name,
            source,
            payload,
            native_call,
            environments: Default::default(),
        };

        let result = self
            .registry
            .dispatch_any_with_state(invocation, call_state)
            .await;
        if let Some(stop) = worker_stop
            && !result
                .as_ref()
                .is_ok_and(|output| output.result.success_for_logging())
        {
            stop.send_failed.get_or_init(|| ());
        }
        result
    }
}

/// Records the registered inventory once per sampling request, before transport retries.
/// Registrations do not imply model visibility or reachability; hosted tools are excluded.
pub(crate) fn record_registration_metrics(
    router: &ToolRouter,
    telemetry: &SessionTelemetry,
    incremental_tools: bool,
) {
    let mut direct = 0usize;
    let mut direct_model_only = 0usize;
    let mut deferred = 0usize;
    let mut deferred_model_only = 0usize;
    let mut code_mode_only = 0usize;
    let mut hidden = 0usize;
    for tool in router.registry.entries() {
        match tool.exposure {
            ToolExposure::Direct => direct += 1,
            ToolExposure::DirectModelOnly => direct_model_only += 1,
            ToolExposure::Deferred => deferred += 1,
            ToolExposure::DeferredModelOnly => deferred_model_only += 1,
            ToolExposure::CodeModeOnly => code_mode_only += 1,
            ToolExposure::Hidden => hidden += 1,
        }
    }

    let tool_mode = match router.tool_mode {
        ToolMode::Direct => "direct",
        ToolMode::CodeMode => "code_mode",
        ToolMode::CodeModeOnly => "code_mode_only",
    };
    let incremental_tools = if incremental_tools { "true" } else { "false" };
    for (exposure, count) in [
        (EXPOSURE_DIRECT, direct),
        (EXPOSURE_DIRECT_MODEL_ONLY, direct_model_only),
        (EXPOSURE_DEFERRED, deferred),
        (EXPOSURE_DEFERRED_MODEL_ONLY, deferred_model_only),
        (EXPOSURE_CODE_MODE_ONLY, code_mode_only),
        (EXPOSURE_HIDDEN, hidden),
    ] {
        telemetry.histogram_with_boundaries(
            TOOL_REGISTRATIONS_METRIC,
            i64::try_from(count).unwrap_or(i64::MAX),
            TOOL_REGISTRATIONS_METRIC_BUCKETS,
            &[
                ("exposure", exposure),
                ("tool_mode", tool_mode),
                ("incremental_tools", incremental_tools),
            ],
        );
    }
}

#[cfg(test)]
#[path = "router_tests.rs"]
mod tests;
