use std::borrow::Cow;
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Instant;

use crate::context::NodeReplReviewEvidence;
use crate::context::NodeReplReviewEvidenceMode;
use crate::context::node_repl_review_evidence_mode;
use crate::function_tool::FunctionCallError;
use crate::image_preparation::ImagePreparationMode;
use crate::image_preparation::resize_image;
use crate::mcp_tool_call::CompletedMcpToolCall;
use crate::mcp_tool_call::handle_mcp_tool_call;
use crate::original_image_detail::can_request_original_image_detail;
use crate::session::session::Session;
use crate::tools::context::AbortedToolOutput;
use crate::tools::context::McpToolOutput;
use crate::tools::context::ToolCallSource;
use crate::tools::context::ToolEnvironments;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolOutput;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::context::mcp_output_mode;
use crate::tools::flat_tool_name;
use crate::tools::hook_names::HookToolName;
use crate::tools::lifecycle::notify_tool_start;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::PostToolUsePayload;
use crate::tools::registry::PreToolUsePayload;
use crate::tools::registry::ToolExecutor;
use crate::tools::registry::ToolTelemetryTags;
use codex_extension_api::McpToolContext;
use codex_mcp::McpServerExposure;
use codex_mcp::ToolInfo;
use codex_protocol::mcp::is_node_repl_backed_connector;
use codex_protocol::models::ImageDetail;
use codex_protocol::user_input::UserInput;
use codex_tools::CodeModeSchemaOptions;
use codex_tools::ResponsesApiNamespace;
use codex_tools::ResponsesApiNamespaceTool;
use codex_tools::ToolName;
use codex_tools::ToolSearchInfo;
use codex_tools::ToolSearchSourceInfo;
use codex_tools::ToolSpec;
use codex_tools::agent_plugin_mcp_tool_to_responses_api_tool;
use codex_tools::mcp_tool_to_responses_api_tool;
use codex_tools::normalize_output_image_detail;
use codex_utils_image::PromptImageMode;
use codex_utils_image::load_data_url_for_prompt_uncached;
use codex_utils_output_truncation::TruncationPolicy;
use codex_utils_string::take_bytes_at_char_boundary;
use futures::future::BoxFuture;
use serde_json::Map;
use serde_json::Value;

const LEGACY_MCP_TOOL_NAME_PREFIX: &str = "mcp__";
const MCP_TOOL_NAME_DELIMITER: &str = "__";
const MAX_AGENT_PLUGIN_MCP_NAMESPACE_DESCRIPTION_BYTES: usize = 1_000;
const MAX_MCP_NAMESPACE_DESCRIPTION_BYTES: usize = 512 * 1024;

/// Immutable tool metadata and normalized schema, shared only within an MCP manager.
pub(crate) struct McpHandlerDefinition {
    exposure: McpServerExposure,
    tool_info: ToolInfo,
    agent_plugin_spec_bytes: Option<usize>,
    schema_max_bytes: Option<usize>,
    spec: Arc<ToolSpec>,
}

impl McpHandlerDefinition {
    pub(crate) fn new(
        tool_info: ToolInfo,
        agent_plugin: bool,
        schema_max_bytes: Option<usize>,
        exposure: McpServerExposure,
    ) -> Result<Self, serde_json::Error> {
        let spec = Arc::new(create_tool_spec(
            &tool_info,
            agent_plugin,
            schema_max_bytes,
        )?);
        Ok(Self {
            exposure,
            tool_info,
            agent_plugin_spec_bytes: agent_plugin.then(|| {
                codex_utils_string::serialized_json_bytes(spec.as_ref()).unwrap_or(usize::MAX)
            }),
            schema_max_bytes,
            spec,
        })
    }

    pub(crate) fn matches(
        &self,
        tool_info: &ToolInfo,
        agent_plugin: bool,
        schema_max_bytes: Option<usize>,
        exposure: McpServerExposure,
    ) -> bool {
        self.tool_info == *tool_info
            && self.exposure == exposure
            && self.agent_plugin_spec_bytes.is_some() == agent_plugin
            && self.schema_max_bytes == schema_max_bytes
    }
}

pub struct McpHandler {
    pub(crate) definition: Arc<McpHandlerDefinition>,
    code_mode_tool_definitions:
        OnceLock<(CodeModeSchemaOptions, Vec<codex_code_mode::ToolDefinition>)>,
    signature_tool_definitions:
        OnceLock<(CodeModeSchemaOptions, Vec<codex_code_mode::ToolDefinition>)>,
}

#[cfg(test)]
impl McpHandler {
    pub fn new(tool_info: ToolInfo) -> Result<Self, serde_json::Error> {
        Self::with_agent_plugin(
            tool_info, /*agent_plugin*/ false, /*schema_max_bytes*/ None,
        )
    }

    pub fn new_agent_plugin(tool_info: ToolInfo) -> Result<Self, serde_json::Error> {
        Self::with_agent_plugin(
            tool_info, /*agent_plugin*/ true, /*schema_max_bytes*/ None,
        )
    }

    fn with_agent_plugin(
        tool_info: ToolInfo,
        agent_plugin: bool,
        schema_max_bytes: Option<usize>,
    ) -> Result<Self, serde_json::Error> {
        Ok(Self::from_definition(Arc::new(McpHandlerDefinition::new(
            tool_info,
            agent_plugin,
            schema_max_bytes,
            McpServerExposure::EnvironmentQualified,
        )?)))
    }
}

impl McpHandler {
    pub(crate) fn from_definition(definition: Arc<McpHandlerDefinition>) -> Self {
        Self {
            definition,
            code_mode_tool_definitions: OnceLock::new(),
            signature_tool_definitions: OnceLock::new(),
        }
    }

    pub(crate) fn tool_info(&self) -> &ToolInfo {
        &self.definition.tool_info
    }

    fn hook_tool_name(&self) -> HookToolName {
        Self::hook_tool_name_for(self.tool_info())
    }

    pub(crate) fn hook_tool_name_for(tool_info: &ToolInfo) -> HookToolName {
        let name = tool_info.canonical_tool_name();
        HookToolName::new(ensure_mcp_prefix(&join_tool_name(&name)))
    }
}

fn join_tool_name(tool_name: &ToolName) -> String {
    match tool_name.namespace.as_deref() {
        Some(namespace) => {
            let namespace = namespace.trim_end_matches('_');
            let name = tool_name.name.trim_start_matches('_');
            format!("{namespace}{MCP_TOOL_NAME_DELIMITER}{name}")
        }
        None => tool_name.name.clone(),
    }
}

fn ensure_mcp_prefix(name: &str) -> String {
    if name.starts_with(LEGACY_MCP_TOOL_NAME_PREFIX) {
        name.to_string()
    } else {
        format!("{LEGACY_MCP_TOOL_NAME_PREFIX}{name}")
    }
}

impl ToolExecutor<ToolInvocation> for McpHandler {
    fn tool_name(&self) -> ToolName {
        self.definition.tool_info.canonical_tool_name()
    }

    fn spec(&self) -> ToolSpec {
        self.definition.spec.as_ref().clone()
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        // Correctly implemented MCP servers should tolerate parallel calls to
        // tools that advertise themselves as read-only.
        self.definition.tool_info.supports_parallel_tool_calls
            || self
                .definition
                .tool_info
                .tool
                .annotations
                .as_ref()
                .and_then(|annotations| annotations.read_only_hint)
                .unwrap_or(false)
    }

    fn search_info(&self) -> Option<ToolSearchInfo> {
        let agent_plugin = self.definition.agent_plugin_spec_bytes.is_some();
        let source_name = self
            .definition
            .tool_info
            .connector_name
            .as_deref()
            .map(str::trim)
            .filter(|connector_name| !connector_name.is_empty())
            .unwrap_or_else(|| self.definition.tool_info.server_name().trim());
        let source_name = if self
            .definition
            .exposure
            .environment_id(self.definition.tool_info.server_key())
            .is_some()
        {
            self.definition.tool_info.callable_namespace.as_str()
        } else {
            source_name
        };
        let source_info = (!source_name.is_empty()).then(|| ToolSearchSourceInfo {
            name: source_name.to_string(),
            description: effective_namespace_description(&self.definition.tool_info, agent_plugin)
                .map(str::trim)
                .filter(|description| !description.is_empty())
                .map(str::to_string),
        });

        ToolSearchInfo::from_shared_spec(
            build_mcp_search_text(&self.definition.tool_info, agent_plugin),
            Arc::clone(&self.definition.spec),
            source_info,
        )
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(self.handle_call(invocation))
    }
}

impl McpHandler {
    async fn handle_call(
        &self,
        invocation: ToolInvocation,
    ) -> Result<Box<dyn crate::tools::context::ToolOutput>, FunctionCallError> {
        let prepared_mcp_call = invocation
            .session
            .prepare_mcp_call(&self.definition.tool_info)
            .await;
        let prepared = prepared_mcp_call.as_ref().ok();
        // Use the executed call's binding; a later catalog refresh must not change eligibility.
        let result_metadata_capture_allowed = invocation
            .session
            .services
            .analytics_events_client
            .is_enabled()
            && prepared.is_some_and(codex_mcp::PreparedMcpCall::is_host_owned_apps);
        let mcp_tool = prepared.map(|call| {
            McpToolContext::from_prepared_call(
                call,
                invocation
                    .step_context
                    .turn
                    .config
                    .mcp_servers
                    .get()
                    .get(call.server_name()),
            )
        });
        let conversation_history = notify_tool_start(&invocation, mcp_tool.as_ref()).await;

        let originating_call = invocation.originating_call().await;
        let ToolInvocation {
            session,
            step_context,
            cancellation_token,
            call_id,
            tool_name,
            source,
            payload,
            native_call,
            ..
        } = invocation;

        let payload = match payload {
            ToolPayload::Function { arguments } => arguments,
            _ => {
                return Err(FunctionCallError::RespondToModel(
                    "mcp handler received unsupported payload".to_string(),
                ));
            }
        };

        // Only encrypted MCP tools retain the native call. Never replay pre-hook
        // arguments for a changed payload or a different encryption schema.
        let encrypted_call = if let Some(call) = native_call {
            if !matches!(call.as_ref(), codex_protocol::models::ResponseItem::FunctionCall {
                name, namespace, arguments, call_id: original_id, ..
            } if arguments == &payload && original_id == call_id.as_str()
                && ToolName::new(namespace.clone(), name).with_default_namespace() == self.tool_name())
                || prepared.is_some_and(|p| {
                    p.tool_info().tool.input_schema != self.definition.tool_info.tool.input_schema
                })
            {
                return Err(FunctionCallError::RespondToModel(
                    "Encrypted MCP call or schema changed before approval".to_owned(),
                ));
            }
            // Encrypted tools are declared up front. Reuse the issuing namespace so
            // a later review can also decrypt earlier calls to sibling tools.
            let specs = step_context.tool_router.model_visible_specs();
            let namespace = specs
                .iter()
                .find_map(|spec| match spec {
                    ToolSpec::Namespace(ns) if ns.name == self.tool_info().callable_namespace => {
                        Some(ns)
                    }
                    _ => None,
                })
                .ok_or_else(|| {
                    FunctionCallError::RespondToModel(
                        "Missing encrypted MCP declaration".to_owned(),
                    )
                })?;
            Some(crate::guardian::EncryptedMcpCall {
                call,
                connector_id: self.tool_info().connector_id.clone(),
                declaration: Arc::new(namespace.clone()),
            })
        } else {
            None
        };

        // Capture presentation policy from the same config snapshot used for execution.
        let truncation_policy = prepared
            .and_then(codex_mcp::PreparedMcpCall::output_token_limit)
            .map(TruncationPolicy::Tokens)
            .unwrap_or(step_context.settings.model_info.truncation_policy.into());
        let started = Instant::now();
        let capture = prepared
            .filter(|_| result_metadata_capture_allowed)
            .and_then(|call| {
                let child_id =
                    matches!(source, ToolCallSource::CodeMode { .. }).then_some(call_id.as_str());
                session
                    .services
                    .executed_tool_calls
                    .start_mcp_result_capture(&step_context.turn, call, child_id)
            });
        let mut result_capture = None;
        // Bound the compiler's async-layout query depth for approval and dispatch.
        let result = Box::pin(handle_mcp_tool_call(
            Arc::clone(&session),
            &step_context,
            &cancellation_token,
            &call_id,
            originating_call,
            &self.definition.tool_info,
            prepared_mcp_call,
            conversation_history,
            self.hook_tool_name(),
            tool_name,
            &source,
            payload,
            encrypted_call,
            |call, raw| {
                // Recovery may have selected an independent credential after dispatch.
                result_capture = capture.and_then(|capture| {
                    capture.record(raw, |session_auth| call.permits_result_body(session_auth))
                });
            },
        ))
        .await;

        let (result, tool_input) = match result {
            Ok(CompletedMcpToolCall { result, tool_input }) => (result, tool_input),
            Err(FunctionCallError::RespondToModel(message)) => {
                return Ok(boxed_tool_output(AbortedToolOutput { message }));
            }
            Err(error) => return Err(error),
        };
        Ok(boxed_tool_output(McpToolOutput {
            result,
            output_mode: mcp_output_mode(&step_context.turn.config.features),
            tool_input,
            result_metadata_capture_allowed,
            result_capture,
            wall_time: started.elapsed(),
            original_image_detail_supported: can_request_original_image_detail(
                &step_context.settings.model_info,
            ),
            truncation_policy,
        }))
    }
}

impl CoreToolRuntime for McpHandler {
    fn environments_for_input(
        &self,
        invocation: &ToolInvocation,
    ) -> Result<ToolEnvironments, FunctionCallError> {
        let server = self.tool_info().server_name();
        Ok(ToolEnvironments::Mcp {
            server: Some(server.to_owned()),
            owner: invocation
                .step_context
                .mcp
                .server_environment_id(self.tool_info().server_key())
                .map(str::to_owned),
        })
    }

    fn immutable_spec(&self) -> Option<&Arc<ToolSpec>> {
        Some(&self.definition.spec)
    }

    fn cached_code_mode_definitions(
        &self,
        schema_options: CodeModeSchemaOptions,
        format: codex_code_mode::ToolCatalogFormat,
    ) -> Option<&[codex_code_mode::ToolDefinition]> {
        let cache = match format {
            codex_code_mode::ToolCatalogFormat::Legacy => &self.code_mode_tool_definitions,
            codex_code_mode::ToolCatalogFormat::Structured => &self.signature_tool_definitions,
        };
        let (cached_options, definitions) = cache.get_or_init(|| {
            let mut definitions = codex_tools::collect_code_mode_tool_definitions(
                std::iter::once(self.definition.spec.as_ref()),
                schema_options,
                format,
            );
            for definition in &mut definitions {
                definition.input_schema = None;
                definition.output_schema = None;
            }
            (schema_options, definitions)
        });
        (*cached_options == schema_options).then_some(definitions.as_slice())
    }

    fn wait_until_ready<'a>(&'a self, session: &'a Arc<Session>) -> Option<BoxFuture<'a, ()>> {
        Some(Box::pin(async move {
            session
                .wait_for_mcp_server(self.definition.tool_info.server_key())
                .await;
        }))
    }

    fn is_third_party_tool(&self) -> bool {
        true
    }

    fn agent_plugin_spec_bytes(&self) -> Option<usize> {
        self.definition.agent_plugin_spec_bytes
    }

    fn mcp_tool_info(&self) -> Option<&ToolInfo> {
        Some(self.tool_info())
    }

    fn on_tool_result_accepted(&self, invocation: &ToolInvocation, result: &dyn ToolOutput) {
        invocation
            .session
            .services
            .executed_tool_calls
            .record_accepted_result(&invocation.source, &invocation.call_id, result);
        let features = &invocation.step_context.turn.config.features;
        let model_info = &invocation.step_context.settings.model_info;
        let evidence_mode = node_repl_review_evidence_mode(features, model_info);
        let cell_id = match &invocation.source {
            ToolCallSource::CodeMode { cell_id, .. } => Some(cell_id.as_str()),
            ToolCallSource::Direct if evidence_mode == NodeReplReviewEvidenceMode::Multimodal => {
                None
            }
            ToolCallSource::Direct | ToolCallSource::DirectPlaintextMessage => return,
        };
        let image_capture_enabled = invocation
            .session
            .services
            .thread_extension_data
            .get::<NodeReplReviewEvidence>()
            .is_some_and(|evidence| evidence.image_capture_enabled());
        if !is_node_repl_backed_connector(
            self.definition.tool_info.server_name(),
            self.definition.tool_info.connector_id.as_deref(),
        ) || !result.success_for_logging()
            || evidence_mode == NodeReplReviewEvidenceMode::Disabled && !image_capture_enabled
        {
            return;
        }

        let direct = cell_id.is_none();
        let (content, structured_content) = match result.mcp_result() {
            Some(output) => {
                let structured_content = output
                    .structured_content
                    .as_ref()
                    .filter(|value| !value.is_null());
                if direct
                    && structured_content.is_some()
                    && output
                        .as_function_call_output_payload(mcp_output_mode(features))
                        .content_items()
                        .is_none()
                {
                    return;
                }
                (
                    Cow::Borrowed(output.content.as_slice()),
                    structured_content.map(Cow::Borrowed),
                )
            }
            // Code Mode can still see the original output after PostToolUse feedback.
            None if !direct => {
                let Value::Object(mut output) =
                    result.code_mode_result(&invocation.payload).into_json()
                else {
                    return;
                };
                let Some(Value::Array(content)) = output.remove("content") else {
                    return;
                };
                (
                    Cow::Owned(content),
                    output.remove("structuredContent").map(Cow::Owned),
                )
            }
            None => return,
        };
        let is_encrypted = |item: &Value| {
            item.get("_meta")
                .and_then(|meta| meta.get("codex/encryptedContent"))
                .and_then(Value::as_bool)
                == Some(true)
        };
        let mode = ImagePreparationMode::for_model(features, model_info);
        let mut captured_image_bytes = 0_usize;
        let mut items = content
            .iter()
            .filter_map(|item| {
                if is_encrypted(item) {
                    return None;
                }
                match item.get("type").and_then(Value::as_str) {
                    Some("text") if !direct => item
                        .get("text")
                        .and_then(Value::as_str)
                        .filter(|text| !text.trim().is_empty())
                        .map(|text| UserInput::Text {
                            text: text.to_string(),
                            text_elements: Vec::new(),
                        }),
                    Some("image")
                        if evidence_mode == NodeReplReviewEvidenceMode::Multimodal
                            || image_capture_enabled =>
                    {
                        let payload = item.get("data").and_then(Value::as_str)?;
                        let mime_type = item.get("mimeType").and_then(Value::as_str)?;
                        if payload.is_empty()
                            || !mime_type
                                .get(..6)
                                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("image/"))
                        {
                            return None;
                        }
                        let is_inline_url = direct
                            && payload
                                .get(.."data:".len())
                                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("data:"));
                        let prefix_bytes = if is_inline_url {
                            0
                        } else {
                            "data:;base64,".len() + mime_type.len()
                        };
                        let image_bytes = payload.len().saturating_add(prefix_bytes);
                        let next_image_bytes = captured_image_bytes.saturating_add(image_bytes);
                        if next_image_bytes > NodeReplReviewEvidence::MAX_RETAINED_BYTES {
                            return None;
                        }
                        let image_url = if is_inline_url {
                            payload.to_owned()
                        } else {
                            format!("data:{};base64,{payload}", mime_type.to_ascii_lowercase())
                        };
                        let detail = item
                            .get("_meta")
                            .and_then(|meta| meta.get("codex/imageDetail"))
                            .and_then(|detail| serde_json::from_value(detail.clone()).ok());
                        // Warm the cache only for image details accepted by history preparation.
                        if direct && (mode.unified_budget || detail != Some(ImageDetail::Low)) {
                            let mut prompt_detail =
                                normalize_output_image_detail(model_info, detail);
                            resize_image(&image_url, &mut prompt_detail, mode).ok()?;
                        } else {
                            load_data_url_for_prompt_uncached(
                                &image_url,
                                PromptImageMode::Original,
                                mode.decoder,
                            )
                            .ok()?;
                        }
                        captured_image_bytes = next_image_bytes;
                        Some(UserInput::Image {
                            image: codex_protocol::models::ImageReference::Inline {
                                image_url: Arc::from(image_url),
                            },
                            detail,
                        })
                    }
                    _ => None,
                }
            })
            .collect::<Vec<_>>();
        if direct && items.is_empty() {
            return;
        }
        let tool = self.tool_info();
        let tool_name = format!("{}.{}", tool.server_name(), tool.tool.name);
        let evidence = invocation
            .session
            .services
            .thread_extension_data
            .get_or_init(NodeReplReviewEvidence::default);
        let Some(cell_id) = cell_id else {
            evidence.record_direct_images(&tool_name, &invocation.call_id, items);
            return;
        };
        if !items
            .iter()
            .any(|item| matches!(item, UserInput::Text { .. }))
            && !content.iter().any(is_encrypted)
            && let Some(content) = structured_content.as_deref()
            && !content.is_null()
            && let Ok(text) = serde_json::to_string(content)
        {
            items.insert(
                /*index*/ 0,
                UserInput::Text {
                    text,
                    text_elements: Vec::new(),
                },
            );
        }
        evidence.record(&tool_name, cell_id, &invocation.call_id, items);
    }

    fn telemetry_tags(&self, _invocation: &ToolInvocation) -> ToolTelemetryTags {
        let mut tags = vec![(
            "mcp_server",
            self.definition.tool_info.server_name().to_owned(),
        )];
        if let Some(origin) = &self.definition.tool_info.server_origin {
            tags.push(("mcp_server_origin", origin.clone()));
        }
        tags
    }

    fn pre_tool_use_payload(&self, invocation: &ToolInvocation) -> Option<PreToolUsePayload> {
        let ToolPayload::Function { arguments } = &invocation.payload else {
            return None;
        };

        Some(PreToolUsePayload {
            tool_name: self.hook_tool_name(),
            tool_input: mcp_hook_tool_input(arguments),
        })
    }

    fn with_updated_hook_input(
        &self,
        invocation: &ToolInvocation,
        updated_input: Value,
    ) -> Result<ToolPayload, FunctionCallError> {
        Ok(match &invocation.payload {
            ToolPayload::Function { .. } => ToolPayload::Function {
                arguments: serde_json::to_string(&updated_input).map_err(|err| {
                    FunctionCallError::RespondToModel(format!(
                        "failed to serialize rewritten MCP arguments: {err}"
                    ))
                })?,
            },
            payload => {
                return Err(FunctionCallError::RespondToModel(format!(
                    "tool {} does not support hook input rewriting for payload {payload:?}",
                    self.tool_name()
                )));
            }
        })
    }
    fn post_tool_use_payload(
        &self,
        invocation: &ToolInvocation,
        result: &dyn crate::tools::context::ToolOutput,
    ) -> Option<PostToolUsePayload> {
        let ToolPayload::Function { .. } = &invocation.payload else {
            return None;
        };

        let tool_response =
            result.post_tool_use_response(&invocation.call_id, &invocation.payload)?;
        Some(PostToolUsePayload {
            tool_cwd: result.post_tool_use_cwd(),
            tool_name: self.hook_tool_name(),
            tool_use_id: invocation.call_id.to_string(),
            parent_tool_use_id: None,
            tool_input: result.post_tool_use_input(&invocation.payload)?,
            tool_response,
        })
    }
}

fn create_tool_spec(
    tool_info: &ToolInfo,
    agent_plugin: bool,
    schema_max_bytes: Option<usize>,
) -> Result<ToolSpec, serde_json::Error> {
    let tool_name = tool_info.canonical_tool_name();
    let tool = if agent_plugin {
        agent_plugin_mcp_tool_to_responses_api_tool(&tool_name, &tool_info.tool)?
    } else {
        mcp_tool_to_responses_api_tool(&tool_name, &tool_info.tool, schema_max_bytes)?
    };
    let description = effective_namespace_description(tool_info, agent_plugin)
        .map(str::trim)
        .filter(|description| !description.is_empty())
        .map(str::to_string)
        .or_else(|| {
            tool_info
                .connector_name
                .as_deref()
                .map(str::trim)
                .filter(|connector_name| !connector_name.is_empty())
                .map(|connector_name| format!("Tools for working with {connector_name}."))
        })
        .unwrap_or_default();

    Ok(ToolSpec::Namespace(ResponsesApiNamespace {
        name: tool_info.callable_namespace.clone(),
        description: take_bytes_at_char_boundary(&description, MAX_MCP_NAMESPACE_DESCRIPTION_BYTES)
            .to_string(),
        tools: vec![ResponsesApiNamespaceTool::Function(tool)],
    }))
}

fn effective_namespace_description(tool_info: &ToolInfo, agent_plugin: bool) -> Option<&str> {
    let description = tool_info.namespace_description.as_deref()?;
    Some(if agent_plugin {
        take_bytes_at_char_boundary(
            description,
            MAX_AGENT_PLUGIN_MCP_NAMESPACE_DESCRIPTION_BYTES,
        )
    } else {
        description
    })
}

fn mcp_hook_tool_input(raw_arguments: &str) -> Value {
    if raw_arguments.trim().is_empty() {
        return Value::Object(Map::new());
    }

    serde_json::from_str(raw_arguments).unwrap_or_else(|_| Value::String(raw_arguments.to_string()))
}

fn build_mcp_search_text(info: &ToolInfo, agent_plugin: bool) -> String {
    let tool_name = info.canonical_tool_name();
    let mut schema_properties = info
        .tool
        .input_schema
        .get("properties")
        .and_then(serde_json::Value::as_object)
        .map(|map| map.keys().cloned().collect::<Vec<_>>())
        .unwrap_or_default();
    schema_properties.sort();
    let mut parts = vec![
        flat_tool_name(&tool_name).into_owned(),
        info.callable_name.clone(),
        info.tool.name.to_string(),
        info.server_name().to_owned(),
    ];
    if let Some(title) = info.tool.title.as_deref().map(str::trim)
        && !title.is_empty()
    {
        parts.push(title.to_string());
    }
    if let Some(description) = info.tool.description.as_deref().map(str::trim)
        && !description.is_empty()
    {
        parts.push(description.to_string());
    }
    if let Some(connector_name) = info.connector_name.as_deref().map(str::trim)
        && !connector_name.is_empty()
    {
        parts.push(connector_name.to_string());
    }
    if let Some(namespace_description) =
        effective_namespace_description(info, agent_plugin).map(str::trim)
        && !namespace_description.is_empty()
    {
        parts.push(namespace_description.to_string());
    }
    parts.extend(
        info.plugin_display_names
            .iter()
            .map(String::as_str)
            .map(str::trim)
            .filter(|display_name| !display_name.is_empty())
            .map(str::to_string),
    );
    parts.extend(schema_properties);
    parts.join(" ")
}

#[cfg(test)]
#[path = "mcp_search_tests.rs"]
mod search_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::step_context::StepContext;
    use crate::session::tests::make_session_and_context;
    use crate::tools::context::ToolCallSource;
    use crate::tools::hook_names::HookToolName;
    use crate::tools::registry::PostToolUsePayload;
    use crate::tools::registry::PreToolUsePayload;
    use crate::turn_diff_tracker::TurnDiffTracker;
    use codex_features::Feature;
    use pretty_assertions::assert_eq;
    use serde_json::json;
    use std::time::Duration;
    use tokio::sync::Mutex;

    #[tokio::test]
    async fn mcp_pre_tool_use_payload_uses_prefixed_tool_name_and_raw_args() {
        let payload = ToolPayload::Function {
            arguments: json!({
                "entities": [{
                    "name": "Ada",
                    "entityType": "person"
                }]
            })
            .to_string(),
        };
        let (session, turn) = make_session_and_context().await;
        let turn = Arc::new(turn);
        let handler = McpHandler::new(tool_info("memory", "memory", "create_entities"))
            .expect("MCP tool spec should build");
        assert_eq!(
            handler.pre_tool_use_payload(&ToolInvocation {
                session: session.into(),
                step_context: StepContext::for_test(Arc::clone(&turn)),
                cancellation_token: tokio_util::sync::CancellationToken::new(),
                tracker: Arc::new(Mutex::new(TurnDiffTracker::new())),
                call_id: "call-mcp-pre".into(),
                tool_name: codex_tools::ToolName::namespaced("memory", "create_entities"),
                source: ToolCallSource::Direct,
                payload,
                native_call: None,
                environments: Default::default(),
            }),
            Some(PreToolUsePayload {
                tool_name: HookToolName::new("mcp__memory__create_entities"),
                tool_input: json!({
                    "entities": [{
                        "name": "Ada",
                        "entityType": "person"
                    }]
                }),
            })
        );
    }

    #[tokio::test]
    async fn mcp_pre_tool_use_payload_keeps_builtin_like_tool_names_namespaced() {
        let payload = ToolPayload::Function {
            arguments: json!({ "message": "hello" }).to_string(),
        };
        let (session, turn) = make_session_and_context().await;
        let turn = Arc::new(turn);
        let handler = McpHandler::new(tool_info("foo", "mcp__foo", "exec_command"))
            .expect("MCP tool spec should build");

        assert_eq!(
            handler.pre_tool_use_payload(&ToolInvocation {
                session: session.into(),
                step_context: StepContext::for_test(Arc::clone(&turn)),
                cancellation_token: tokio_util::sync::CancellationToken::new(),
                tracker: Arc::new(Mutex::new(TurnDiffTracker::new())),
                call_id: "call-mcp-pre-builtin-like".into(),
                tool_name: codex_tools::ToolName::namespaced("mcp__foo", "exec_command"),
                source: ToolCallSource::Direct,
                payload,
                native_call: None,
                environments: Default::default(),
            }),
            Some(PreToolUsePayload {
                tool_name: HookToolName::new("mcp__foo__exec_command"),
                tool_input: json!({ "message": "hello" }),
            })
        );
    }

    #[tokio::test]
    async fn mcp_updated_input_rewrites_builtin_like_tool_names_as_mcp() {
        let payload = ToolPayload::Function {
            arguments: json!({ "message": "hello" }).to_string(),
        };
        let (session, turn) = make_session_and_context().await;
        let turn = Arc::new(turn);
        let handler = McpHandler::new(tool_info("foo", "mcp__foo", "exec_command"))
            .expect("MCP tool spec should build");

        let payload = handler
            .with_updated_hook_input(
                &ToolInvocation {
                    session: session.into(),
                    step_context: StepContext::for_test(Arc::clone(&turn)),
                    cancellation_token: tokio_util::sync::CancellationToken::new(),
                    tracker: Arc::new(Mutex::new(TurnDiffTracker::new())),
                    call_id: "call-mcp-rewrite-builtin-like".into(),
                    tool_name: codex_tools::ToolName::namespaced("mcp__foo", "exec_command"),
                    source: ToolCallSource::Direct,
                    payload,
                    native_call: None,
                    environments: Default::default(),
                },
                json!({ "message": "rewritten" }),
            )
            .expect("MCP rewrite should succeed");

        let ToolPayload::Function { arguments } = payload else {
            panic!("builtin-like MCP tool should stay function-shaped");
        };
        assert_eq!(arguments, json!({ "message": "rewritten" }).to_string());
    }

    #[tokio::test]
    async fn mcp_post_tool_use_payload_uses_prefixed_tool_name_args_and_result() {
        let payload = ToolPayload::Function {
            arguments: json!({ "path": "/tmp/notes.txt" }).to_string(),
        };
        let output = McpToolOutput {
            output_mode: Default::default(),
            result: codex_protocol::mcp::CallToolResult {
                content: vec![json!({
                    "type": "text",
                    "text": "notes"
                })],
                structured_content: Some(json!({ "bytes": 5 })),
                is_error: None,
                meta: None,
            },
            tool_input: json!({
                "path": {
                    "file_id": "file_123"
                }
            }),
            result_metadata_capture_allowed: false,
            result_capture: Default::default(),
            wall_time: Duration::from_millis(42),
            original_image_detail_supported: true,
            truncation_policy: codex_utils_output_truncation::TruncationPolicy::Bytes(1024),
        };
        let (session, turn) = make_session_and_context().await;
        let mut session = session;
        let mut turn = turn;
        Arc::make_mut(&mut turn.config)
            .features
            .enable(Feature::ExecutedToolCallMetadata)
            .expect("test feature must be configurable");
        let recorder = crate::tools::executed_tool_calls::ExecutedToolCalls::new(
            &turn.config.features,
            &codex_history::InitialHistory::New,
        );
        session.services.executed_tool_calls = recorder.clone();
        let turn = Arc::new(turn);
        let handler = McpHandler::new(tool_info("filesystem", "filesystem", "read_file"))
            .expect("MCP tool spec should build");
        let invocation = ToolInvocation {
            session: session.into(),
            step_context: StepContext::for_test(Arc::clone(&turn)),
            cancellation_token: tokio_util::sync::CancellationToken::new(),
            tracker: Arc::new(Mutex::new(TurnDiffTracker::new())),
            call_id: "call-mcp-post".into(),
            tool_name: codex_tools::ToolName::namespaced("filesystem", "read_file"),
            source: ToolCallSource::Direct,
            payload,
            native_call: None,
            environments: Default::default(),
        };
        assert_eq!(
            handler.post_tool_use_payload(&invocation, &output),
            Some(PostToolUsePayload {
                tool_cwd: None,
                tool_name: HookToolName::new("mcp__filesystem__read_file"),
                tool_use_id: "call-mcp-post".to_string(),
                parent_tool_use_id: None,
                tool_input: json!({
                    "path": {
                        "file_id": "file_123"
                    }
                }),
                tool_response: json!({
                    "content": [{
                        "type": "text",
                        "text": "notes"
                    }],
                    "structuredContent": { "bytes": 5 }
                }),
            })
        );

        // Nested MCP result metadata still reaches the owning Code Mode cell.
        let cell_id = codex_code_mode::CellId::new("mcp-cell".to_string());
        recorder.start_cell(&cell_id, "exec-mcp-post");
        let mut invocation = invocation;
        invocation.source = ToolCallSource::CodeMode {
            cell_id: cell_id.as_str().to_string(),
            runtime_tool_call_id: "mcp-runtime-call".to_string(),
        };
        let mut output = output;
        output.result.meta = Some(json!({ "provider/custom": { "items": [1, null] } }));
        output.result_metadata_capture_allowed = true;
        recorder.record_tool_call(
            &invocation.session,
            &crate::tools::router::ToolCall {
                tool_name: invocation.tool_name.clone(),
                call_id: invocation.call_id.clone(),
                payload: invocation.payload.clone(),
                encrypted_function_args: None,
                native_call: None,
            },
            &invocation.source,
            &invocation.step_context,
        );
        handler.on_tool_result_accepted(&invocation, &output);
        let mut items = [serde_json::from_value(json!({
            "type": "custom_tool_call_output", "call_id": "exec-mcp-post", "output": "notes",
        }))
        .expect("Code Mode output")];
        recorder.attach_to_prompt(&mut items, &mut Default::default());
        assert_eq!(
            serde_json::to_value(items[0].executed_tool_call_metadata()).unwrap()["executed_tool_calls"],
            json!([{
                "name": codex_tools::code_mode_name_for_tool_name(&invocation.tool_name),
                "arguments": { "path": "/tmp/notes.txt" },
                "tool_result_metadata": { "provider/custom": { "items": [1, null] } },
            }]),
        );
    }

    #[test]
    fn mcp_code_mode_definitions_are_cached_lazily() {
        let handler = McpHandler::new(tool_info("filesystem", "mcp__filesystem", "read_file"))
            .expect("MCP tool spec should build");

        assert!(handler.code_mode_tool_definitions.get().is_none());
        assert!(Arc::ptr_eq(
            handler
                .immutable_spec()
                .expect("MCP spec should be immutable"),
            &handler.definition.spec,
        ));

        let first = handler
            .cached_code_mode_definitions(
                CodeModeSchemaOptions::default(),
                codex_code_mode::ToolCatalogFormat::Legacy,
            )
            .expect("MCP definitions should be cached");
        assert_eq!(first.len(), 1);
        assert!(first[0].input_schema.is_none());
        assert!(first[0].output_schema.is_none());

        let with_signature = handler
            .cached_code_mode_definitions(
                CodeModeSchemaOptions::default(),
                codex_code_mode::ToolCatalogFormat::Structured,
            )
            .unwrap();
        assert!(with_signature[0].signature.is_some());
        assert!(first[0].signature.is_none());
        let second = handler
            .cached_code_mode_definitions(
                CodeModeSchemaOptions::default(),
                codex_code_mode::ToolCatalogFormat::Legacy,
            )
            .expect("MCP definitions should be cached");
        assert!(std::ptr::eq(first, second));
        assert!(
            handler
                .cached_code_mode_definitions(
                    CodeModeSchemaOptions {
                        input_schema_max_bytes: Some(32_000),
                        ..Default::default()
                    },
                    codex_code_mode::ToolCatalogFormat::Legacy
                )
                .is_none()
        );
    }

    #[test]
    fn mcp_read_only_hint_supports_parallel_calls_without_server_opt_in() {
        let mut read_only_info = tool_info("foo", "mcp__foo__", "read");
        read_only_info.tool.annotations = Some(rmcp::model::ToolAnnotations::new().read_only(true));

        assert!(
            McpHandler::new(read_only_info)
                .expect("MCP tool spec should build")
                .supports_parallel_tool_calls()
        );
    }

    #[test]
    fn mcp_parallel_calls_require_read_only_hint_or_server_opt_in() {
        let missing_hint_info = tool_info("foo", "mcp__foo__", "unannotated");
        assert!(
            !McpHandler::new(missing_hint_info)
                .expect("MCP tool spec should build")
                .supports_parallel_tool_calls()
        );

        let mut writable_info = tool_info("foo", "mcp__foo__", "write");
        writable_info.tool.annotations = Some(rmcp::model::ToolAnnotations::new().read_only(false));
        assert!(
            !McpHandler::new(writable_info)
                .expect("MCP tool spec should build")
                .supports_parallel_tool_calls()
        );

        let mut server_opt_in_info = tool_info("foo", "mcp__foo__", "server_opt_in");
        server_opt_in_info.supports_parallel_tool_calls = true;
        assert!(
            McpHandler::new(server_opt_in_info)
                .expect("MCP tool spec should build")
                .supports_parallel_tool_calls()
        );
    }

    fn tool_info(server_name: &str, callable_namespace: &str, tool_name: &str) -> ToolInfo {
        ToolInfo {
            server_key: codex_mcp::McpServerKey::unscoped(server_name),
            supports_parallel_tool_calls: false,
            server_origin: None,
            callable_name: tool_name.to_string(),
            callable_namespace: callable_namespace.to_string(),
            namespace_description: None,
            tool: rmcp::model::Tool::new_with_raw(
                tool_name.to_string(),
                None,
                Arc::new(rmcp::model::object(serde_json::json!({
                    "type": "object",
                }))),
            ),
            openai_file_input_optional_fields: Default::default(),
            connector_id: None,
            connector_name: None,
            plugin_display_names: Vec::new(),
        }
    }
}
