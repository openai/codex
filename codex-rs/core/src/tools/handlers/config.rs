//! Deferred settings tools. The user chooses whether to apply the exact proposal
//! shown in the confirmation.

use super::parse_arguments;
use crate::function_tool::FunctionCallError::RespondToModel;
use crate::mcp_tool_call::allows_mcp_elicitation;
use crate::session::ProposedSettings;
use crate::tools::context::ToolCallSource;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;
use codex_mcp::McpServerKey;
use codex_protocol::approvals::ElicitationRequest;
use codex_rmcp_client::ElicitationAction;
use codex_tools::JsonSchema;
use codex_tools::JsonToolOutput;
use codex_tools::ResponsesApiNamespace;
use codex_tools::ResponsesApiNamespaceTool;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolExecutorFuture;
use codex_tools::ToolName;
use codex_tools::ToolSearchInfo;
use codex_tools::ToolSpec;
use rmcp::model::RequestId;
use serde_json::Value;
use serde_json::json;
use std::collections::BTreeMap;
use std::sync::Arc;

const LIMIT: &str = "max_concurrent_subagents";

pub(crate) enum ConfigTool {
    List,
    Update,
}

impl ConfigTool {
    pub(crate) const NAMESPACE: &'static str = "codex_settings";
}

impl ToolExecutor<ToolInvocation> for ConfigTool {
    fn tool_name(&self) -> ToolName {
        ToolName::namespaced(
            Self::NAMESPACE,
            match self {
                Self::List => "list",
                Self::Update => "update",
            },
        )
    }

    // Advertise the deferred namespace and let exec discover the schemas.
    // Direct tool search would offer calls that can only run inside a cell.
    fn search_info(&self) -> Option<ToolSearchInfo> {
        None
    }

    fn spec(&self) -> ToolSpec {
        let (description, properties) = match self {
            Self::List => (
                "Read current settings, supported reasoning levels and which fields can change. A null subagent limit means subagents are disabled.",
                BTreeMap::new(),
            ),
            Self::Update => (
                "Propose a settings change for the user to approve for this session. Yield the cell to keep working. Check the result before relying on the changes.",
                BTreeMap::from([(
                    LIMIT.into(),
                    JsonSchema::integer(Some(
                        "Positive limit on concurrent subagents, excluding you. Shared with your workers.".into(),
                    )),
                )]),
            ),
        };
        ToolSpec::Namespace(ResponsesApiNamespace {
            name: Self::NAMESPACE.into(),
            description: "Inspect your Codex settings, including reasoning effort and subagent concurrency. Propose changes for the user to approve.".into(),
            tools: vec![ResponsesApiNamespaceTool::Function(ResponsesApiTool {
                name: self.tool_name().name,
                description: description.into(),
                strict: false,
                defer_loading: None,
                parameters: JsonSchema::object(
                    properties,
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
                    "Use tools.codex_settings__list or tools.codex_settings__update inside exec."
                        .into(),
                ));
            }
            let ToolPayload::Function { arguments } = &invocation.payload else {
                return Err(RespondToModel("Expected function arguments.".into()));
            };
            let turn = &invocation.step_context.turn;
            let session = &invocation.session;
            let runtime = &session.services.local_agent_runtime;
            let target = session
                .live_turn_settings(&turn.sub_id)
                .await
                .filter(|target| Arc::ptr_eq(&target.turn, turn))
                .ok_or_else(|| RespondToModel("This turn is no longer active.".into()))?;
            let model = &target.current.model_info;
            let can_confirm = invocation
                .step_context
                .tool_router
                .exposes_tool(&Self::Update.tool_name())
                && allows_mcp_elicitation(target.current.approval_policy());
            let can_change_limit = can_confirm
                && turn.multi_agent_version.uses_v2_runtime()
                && runtime.supports_subagent_limit_update()
                && session.host_turn_admission().is_none();

            let change: ProposedSettings = match self {
                Self::List => {
                    let updatable = if can_change_limit {
                        vec![LIMIT]
                    } else {
                        vec![]
                    };
                    return Ok(boxed_tool_output(JsonToolOutput::new(json!({
                        "reasoning_effort": target.current.effective_reasoning_effort(),
                        "supported_reasoning_efforts": model.supported_reasoning_levels,
                        "max_concurrent_subagents": target.subagent_limit,
                        "updatable": updatable,
                    }))));
                }
                Self::Update => parse_arguments(arguments)?,
            };

            let previous = target
                .subagent_limit
                .filter(|_| can_change_limit)
                .ok_or_else(|| {
                    RespondToModel(
                        "Live subagent limit changes are unavailable in this session.".into(),
                    )
                })?;
            let next = change.max_concurrent_subagents;
            runtime
                .check_subagent_limit(next.get())
                .map_err(RespondToModel)?;
            let request = ElicitationRequest::Form {
                meta: None,
                message: format!(
                    "Update my settings?\n\nMaximum concurrent subagents · {previous} → {next}"
                ),
                requested_schema: json!({
                    "type": "object",
                    "properties": {
                        "scope": {"type": "string", "title": "Your choice", "oneOf": [
                            {"const": "no", "title": "Keep current settings"},
                            {"const": "now", "title": "Apply for this session"}
                        ]}
                    },
                    "required": ["scope"],
                }),
            };
            let response = session
                .request_elicitation(
                    turn,
                    McpServerKey::unscoped(Self::NAMESPACE),
                    RequestId::String(invocation.call_id.to_string().into()),
                    request,
                    Some(&target),
                )
                .await
                .filter(|reply| reply.action == ElicitationAction::Accept)
                .and_then(|reply| reply.content);
            if response
                .as_ref()
                .and_then(|v| v.get("scope"))
                .and_then(Value::as_str)
                != Some("now")
            {
                return Ok(boxed_tool_output(JsonToolOutput::new(json!({
                    "updated": null,
                    "reason": "No change was approved. Do not ask again unless requested.",
                }))));
            }
            session
                .apply_confirmed_settings(&target, &change, &invocation.cancellation_token)
                .await
                .map_err(RespondToModel)?;
            Ok(boxed_tool_output(JsonToolOutput::new(json!({
                "updated": change,
                "scope": "This session, including later turns until the chat unloads.",
                "saved_as_default": false,
            }))))
        })
    }
}

impl CoreToolRuntime for ConfigTool {}
