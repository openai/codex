use crate::function_tool::FunctionCallError;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;
use codex_code_mode::ExecuteRequest;
use codex_prompts::ResolvedModelMessages;
use codex_tools::CodeModeSchemaOptions;
use codex_tools::IndirectNamespacePrefixes;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;

use super::ExecContext;
use super::PUBLIC_TOOL_NAME;
use super::code_mode_schema_options;
use super::handle_runtime_response;
use super::is_exec_tool_name;
use super::output::CodeModeToolOutput;
use super::prepare_code_mode_tool_definitions;
use super::telemetry::CodeModeToolCallGuard;
use super::telemetry::trace_id;

type CodeModeNestedTool = (Arc<ToolSpec>, Option<Arc<dyn CoreToolRuntime>>);

pub struct CodeModeExecuteHandler {
    spec: ToolSpec,
    catalog_format: codex_code_mode::ToolCatalogFormat,
    nested_tool_specs: Vec<CodeModeNestedTool>,
    namespace_instructions: HashMap<String, String>,
}

impl CodeModeExecuteHandler {
    pub(crate) fn new(
        spec: ToolSpec,
        nested_tool_specs: Vec<CodeModeNestedTool>,
        catalog_format: codex_code_mode::ToolCatalogFormat,
    ) -> Self {
        // A connector can supply different guidance per tool, and long server
        // names can share a truncated namespace. Only share identical text.
        let mut shared = HashMap::<&str, Option<&str>>::new();
        for (spec, _) in &nested_tool_specs {
            if let ToolSpec::Namespace(namespace) = spec.as_ref() {
                let instructions = namespace.description.trim();
                let common = shared.entry(&namespace.name).or_insert(Some(instructions));
                if *common != Some(instructions) {
                    *common = None;
                }
            }
        }
        let namespace_instructions = shared
            .into_iter()
            .filter_map(|(name, text)| {
                let text = text.filter(|text| !text.is_empty())?;
                Some((name.to_owned(), text.to_owned()))
            })
            .collect();
        Self {
            spec,
            nested_tool_specs,
            catalog_format,
            namespace_instructions,
        }
    }

    fn build_request(
        &self,
        tool_call_id: String,
        code: &str,
        schema_options: CodeModeSchemaOptions,
        prefixes: &IndirectNamespacePrefixes<'_>,
    ) -> Result<ExecuteRequest, FunctionCallError> {
        let args =
            codex_code_mode::parse_exec_source(code).map_err(FunctionCallError::RespondToModel)?;
        let mut enabled_tools = Vec::with_capacity(self.nested_tool_specs.len());
        for (spec, cached_runtime) in &self.nested_tool_specs {
            let definitions = prepare_code_mode_tool_definitions(
                cached_runtime.as_deref(),
                || Cow::Borrowed(spec.as_ref()),
                schema_options,
                self.catalog_format,
            );
            let start = enabled_tools.len();
            match definitions {
                Cow::Borrowed(definitions) => enabled_tools.extend_from_slice(definitions),
                Cow::Owned(definitions) => enabled_tools.extend(definitions),
            }
            if let ToolSpec::Namespace(namespace) = spec.as_ref()
                && !self.namespace_instructions.contains_key(&namespace.name)
                && !namespace.description.trim().is_empty()
            {
                for tool in &mut enabled_tools[start..] {
                    tool.description = codex_code_mode::description_with_instructions(
                        &tool.description,
                        tool.signature.as_deref(),
                        namespace.description.trim(),
                    );
                }
            }
        }
        enabled_tools.sort_by(|left, right| left.name.cmp(&right.name));
        enabled_tools.dedup_by(|left, right| left.name == right.name);
        prefixes.apply_code_mode(&mut enabled_tools, &self.namespace_instructions);
        Ok(ExecuteRequest {
            tool_call_id,
            enabled_tools,
            namespace_instructions: self.namespace_instructions.clone(),
            source: args.code,
            yield_time_ms: args.yield_time_ms,
            max_output_tokens: args.max_output_tokens,
        })
    }

    async fn execute(
        &self,
        session: std::sync::Arc<crate::session::session::Session>,
        step_context: Arc<crate::session::step_context::StepContext>,
        call_id: String,
        originating_call: Option<crate::tools::context::ToolCallOrigin>,
        code: String,
        telemetry: &mut CodeModeToolCallGuard,
    ) -> Result<CodeModeToolOutput, FunctionCallError> {
        let exec = ExecContext {
            session,
            turn: Arc::clone(&step_context.turn),
        };
        let model_messages = ResolvedModelMessages::from_model(&step_context.settings.model_info);
        let prefixes = step_context
            .tool_router
            .indirect_namespace_prefixes(model_messages.indirect_description_prefixes())
            .map_err(|error| FunctionCallError::Fatal(error.to_string()))?;
        let request = self.build_request(
            call_id.clone(),
            &code,
            code_mode_schema_options(&step_context.turn.config),
            &prefixes,
        )?;
        let source = request.source.clone();
        let max_output_tokens = request.max_output_tokens;
        let started_at = std::time::Instant::now();
        let code_mode = &exec.session.services.code_mode_service;
        let started_cell = code_mode
            .execute(request, Arc::clone(&step_context))
            .await
            .map_err(FunctionCallError::RespondToModel)?;
        let cell_id = started_cell.cell_id.clone();
        tracing::Span::current().record("cell.id", trace_id(cell_id.as_str()));
        telemetry.cell_id = Some(cell_id.to_string());
        exec.session
            .services
            .analytics_events_client
            .track_code_mode_tool_call(codex_analytics::CodeModeToolCallFact::CellStarted {
                thread_id: exec.session.thread_id.to_string(),
                turn_id: exec.turn.sub_id.clone(),
                call_id: call_id.clone(),
                cell_id: cell_id.to_string(),
            });
        exec.session
            .services
            .executed_tool_calls
            .start_cell(&cell_id, &call_id);
        let runtime_cell_id = cell_id.to_string();
        let code_cell_trace = exec
            .session
            .services
            .rollout_thread_trace
            .start_code_cell_trace(
                exec.turn.sub_id.as_str(),
                runtime_cell_id.as_str(),
                call_id.as_str(),
                source.as_str(),
            );
        let starting = code_mode
            .dispatch_broker
            .mark_cell_ready_for_dispatch(&cell_id, originating_call);
        let response = started_cell
            .initial_response()
            .await
            .map_err(FunctionCallError::RespondToModel)?;
        if let Some(code_mode_host_duration) = response.code_mode_host_duration() {
            telemetry.record_code_mode_host_duration(code_mode_host_duration);
        }
        // Record the raw runtime boundary. The model-visible custom-tool output
        // is produced by `handle_runtime_response` and later linked through
        // `CodeCell.output_item_ids` in the reduced trace.
        code_cell_trace.record_initial_response(&response);
        // Yielded cells keep running, so terminal lifecycle is only emitted
        // here when the first response also ended the runtime.
        if matches!(response, codex_code_mode::RuntimeResponse::Yielded { .. }) {
            starting.record_yield(&exec.session, &call_id);
        } else {
            code_cell_trace.record_ended(&response);
            drop(starting);
            exec.session
                .services
                .analytics_events_client
                .track_code_mode_tool_call(codex_analytics::CodeModeToolCallFact::CellClosed {
                    thread_id: exec.session.thread_id.to_string(),
                    turn_id: exec.turn.sub_id.clone(),
                    cell_id: cell_id.to_string(),
                });
        }
        exec.session.services.elicitations.wait_until_clear().await;
        let wall_time = response
            .code_mode_host_duration()
            .unwrap_or_else(|| started_at.elapsed());
        Ok(handle_runtime_response(
            &step_context.settings.model_info,
            response,
            max_output_tokens,
            code_mode.output_truncation(),
            wall_time,
            exec.turn.config.code_mode.experimental_show_cell_overhead,
        ))
    }
}

impl ToolExecutor<ToolInvocation> for CodeModeExecuteHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain(PUBLIC_TOOL_NAME)
    }

    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(self.handle_call(invocation))
    }
}

impl CodeModeExecuteHandler {
    // Default to interrupted if this future is dropped; telemetry::CodeModeToolCallGuard::finish
    // overwrites this handler's captured span on explicit success or failure.
    #[tracing::instrument(
        name = "code_mode.handler.execute",
        level = "info",
        skip_all,
        fields(
            conversation.id = %invocation.session.thread_id,
            turn_id = invocation.step_context.turn.sub_id.as_str(),
            call_id = trace_id(&invocation.call_id),
            cell.id = tracing::field::Empty,
            outcome = "interrupted",
        )
    )]
    async fn handle_call(
        &self,
        invocation: ToolInvocation,
    ) -> Result<Box<dyn crate::tools::context::ToolOutput>, FunctionCallError> {
        let handler_span = tracing::Span::current();
        let originating_call = invocation.originating_call().await;
        let ToolInvocation {
            session,
            step_context,
            call_id,
            tool_name,
            payload,
            ..
        } = invocation;
        let turn = step_context.turn.clone();

        let mut telemetry = CodeModeToolCallGuard::new(
            &session,
            turn.sub_id.clone(),
            turn.turn_metadata_state.clone(),
            call_id.clone(),
            PUBLIC_TOOL_NAME,
            handler_span,
        );
        let result = match payload {
            ToolPayload::Custom { input } if is_exec_tool_name(&tool_name) => self
                .execute(
                    session,
                    step_context,
                    call_id.into(),
                    originating_call,
                    input,
                    &mut telemetry,
                )
                .await
                .map(boxed_tool_output),
            _ => Err(FunctionCallError::RespondToModel(format!(
                "{PUBLIC_TOOL_NAME} expects raw JavaScript source text"
            ))),
        };
        telemetry.finish(
            result
                .as_ref()
                .is_ok_and(|output| output.success_for_logging()),
        );
        result
    }
}

impl CoreToolRuntime for CodeModeExecuteHandler {
    fn matches_kind(&self, payload: &ToolPayload) -> bool {
        matches!(payload, ToolPayload::Custom { .. })
    }
}

#[cfg(test)]
#[path = "execute_handler_tests.rs"]
mod tests;
