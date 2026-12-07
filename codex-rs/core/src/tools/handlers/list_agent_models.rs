//! Exposes current spawn choices without embedding them in the tool schema.

use super::multi_agents_common::function_arguments;
use super::multi_agents_spec::spawn_agent_models_description;
use super::parse_arguments;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::tools::context::FunctionToolOutput;
use crate::tools::context::ToolInvocation;
use crate::tools::context::boxed_tool_output;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;
use codex_models_manager::manager::RefreshStrategy;
use codex_tools::JsonSchema;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use std::collections::BTreeMap;

pub(crate) const LIST_AGENT_MODELS_TOOL_NAME: &str = "list_agent_models";

pub(crate) struct ListAgentModelsHandler;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ListAgentModelsArgs {}

impl ToolExecutor<ToolInvocation> for ListAgentModelsHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain(LIST_AGENT_MODELS_TOOL_NAME)
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        true
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(ResponsesApiTool {
            name: self.tool_name().name,
            description: "List currently available spawn_agent models, descriptions, supported reasoning efforts, defaults, and any selectable service tiers. No arguments.".to_string(),
            strict: false,
            defer_loading: None,
            parameters: JsonSchema::object(BTreeMap::new(), /*required*/ None, Some(false.into())),
            output_schema: None,
        })
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(async move {
            let _: ListAgentModelsArgs = parse_arguments(&function_arguments(invocation.payload)?)?;
            let listing = agent_model_listing(
                &invocation.session,
                &invocation.step_context.turn,
                RefreshStrategy::Offline,
            )
            .await;
            Ok(boxed_tool_output(FunctionToolOutput::from_text(
                listing,
                Some(true),
            )))
        })
    }
}

impl CoreToolRuntime for ListAgentModelsHandler {}

pub(crate) async fn agent_model_listing(
    session: &Session,
    turn: &TurnContext,
    refresh: RefreshStrategy,
) -> String {
    let mut models = session
        .services
        .models_manager
        .list_models(refresh, turn.config.http_client_factory())
        .await;
    for model in &mut models {
        model.service_tiers.retain(|tier| {
            turn.config.multi_agent_v2.expose_spawn_agent_service_tier
                && turn.config.features.service_tier_enabled(&tier.id)
        });
    }
    spawn_agent_models_description(&models, turn.multi_agent_version)
}
