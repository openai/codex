//! Read the settings in effect for the next model request, including changes
//! made after the calling Code Mode cell started.

use crate::function_tool::FunctionCallError::RespondToModel;
use crate::tools::context::ToolCallSource;
use crate::tools::context::ToolInvocation;
use crate::tools::context::boxed_tool_output;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;
use codex_tools::JsonSchema;
use codex_tools::JsonToolOutput;
use codex_tools::ResponsesApiNamespace;
use codex_tools::ResponsesApiNamespaceTool;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolExecutorFuture;
use codex_tools::ToolName;
use codex_tools::ToolSearchInfo;
use codex_tools::ToolSpec;
use serde_json::json;
use std::collections::BTreeMap;
use std::sync::Arc;

pub(crate) struct ConfigTool;

impl ConfigTool {
    pub(crate) const NAMESPACE: &'static str = "codex_settings";
}

impl ToolExecutor<ToolInvocation> for ConfigTool {
    fn tool_name(&self) -> ToolName {
        ToolName::namespaced(Self::NAMESPACE, "list")
    }

    // Advertise the deferred namespace and let exec discover the schemas.
    // Direct tool search would offer calls that can only run inside a cell.
    fn search_info(&self) -> Option<ToolSearchInfo> {
        None
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Namespace(ResponsesApiNamespace {
            name: Self::NAMESPACE.into(),
            description: "Inspect your Codex settings.".into(),
            tools: vec![ResponsesApiNamespaceTool::Function(ResponsesApiTool {
                name: self.tool_name().name,
                description: "Read current settings and supported reasoning levels. A null subagent limit means subagents are disabled.".into(),
                strict: false,
                defer_loading: None,
                parameters: JsonSchema::object(
                    BTreeMap::new(),
                    /*required*/ None,
                    /*additional_properties*/ Some(false.into()),
                ),
                output_schema: None,
            })],
        })
    }

    fn handle(&self, invocation: ToolInvocation) -> ToolExecutorFuture<'_> {
        Box::pin(async move {
            if !matches!(invocation.source, ToolCallSource::CodeMode { .. }) {
                return Err(RespondToModel(
                    "Use tools.codex_settings__list inside exec.".into(),
                ));
            }
            let turn = &invocation.step_context.turn;
            let target = invocation
                .session
                .live_turn_settings(&turn.sub_id)
                .await
                .filter(|target| Arc::ptr_eq(&target.turn, turn))
                .ok_or_else(|| RespondToModel("This turn is no longer active.".into()))?;
            Ok(boxed_tool_output(JsonToolOutput::new(json!({
                "reasoning_effort": target.current.effective_reasoning_effort(),
                "supported_reasoning_efforts": target.current.model_info.supported_reasoning_levels,
                "max_concurrent_subagents": target.subagent_limit,
                "updatable": [],
            }))))
        })
    }
}

impl CoreToolRuntime for ConfigTool {}
