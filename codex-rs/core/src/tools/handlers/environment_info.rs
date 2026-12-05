//! Read the facts for one selection from the step that advertised the tool.

use super::parse_arguments;
use crate::context::world_state::EnvironmentInfo;
use crate::context::world_state::EnvironmentState;
use crate::context::world_state::network_from_turn_context;
use crate::environment_selection::ResolveEnvError;
use crate::environment_selection::TurnEnvironmentState;
use crate::function_tool::FunctionCallError;
use crate::tools::context::ToolEnvironments;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;
use codex_environment_id::RegisteredEnvironmentId;
use codex_tools::JsonSchema;
use codex_tools::JsonToolOutput;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use schemars::r#gen::SchemaSettings;
use serde::Deserialize;
use serde_json::Value;
use serde_json::json;
use std::collections::BTreeMap;

const TOOL_NAME: &str = "environment_info";

pub(crate) struct EnvironmentInfoHandler;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EnvironmentInfoArgs {
    environment_id: RegisteredEnvironmentId,
}

fn selected_environment(
    invocation: &ToolInvocation,
) -> Result<(RegisteredEnvironmentId, &TurnEnvironmentState), FunctionCallError> {
    let ToolPayload::Function { arguments } = &invocation.payload else {
        return Err(FunctionCallError::Fatal(
            "environment_info requires function arguments".to_string(),
        ));
    };
    let EnvironmentInfoArgs { environment_id } = parse_arguments(arguments)?;
    let selection = invocation
        .step_context
        .environments
        .environments
        .iter()
        .find(|state| state.selection().environment_id == environment_id.as_str())
        .ok_or_else(|| ResolveEnvError::NotSelected(environment_id.to_string()))?;
    Ok((environment_id, selection))
}

impl ToolExecutor<ToolInvocation> for EnvironmentInfoHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain(TOOL_NAME)
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        true
    }

    fn spec(&self) -> ToolSpec {
        let schema = SchemaSettings::draft2019_09()
            .with(|settings| settings.option_add_null_type = false)
            .into_generator()
            .into_root_schema_for::<EnvironmentInfo>();
        ToolSpec::Function(ResponsesApiTool {
            name: TOOL_NAME.to_string(),
            description: "Returns the environment's status, cwd, shell and permissions."
                .to_string(),
            strict: false,
            defer_loading: None,
            parameters: JsonSchema::object(
                BTreeMap::from([(
                    "environment_id".to_string(),
                    JsonSchema::string(/*description*/ None),
                )]),
                /*required*/ Some(vec!["environment_id".to_string()]),
                /*additional_properties*/ Some(false.into()),
            ),
            output_schema: Some(json!(schema).into()),
        })
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(async move {
            let (id, selection) = selected_environment(&invocation)?;
            let state = EnvironmentState::for_lookup(selection);
            let domains = network_from_turn_context(&invocation.step_context.turn);
            let value = serde_json::to_value(state.into_info(&id, domains)).map_err(|err| {
                FunctionCallError::Fatal(format!("failed to serialize environment info: {err}"))
            })?;
            Ok(boxed_tool_output(JsonToolOutput::new(value)))
        })
    }
}

impl CoreToolRuntime for EnvironmentInfoHandler {
    fn environments_for_input(
        &self,
        invocation: &ToolInvocation,
    ) -> Result<ToolEnvironments, FunctionCallError> {
        let (_, selection) = selected_environment(invocation)?;
        Ok(match selection {
            TurnEnvironmentState::Ready(env) => ToolEnvironments::single_executor(env),
            TurnEnvironmentState::Starting(_) | TurnEnvironmentState::Failed { .. } => {
                ToolEnvironments::All
            }
        })
    }

    fn with_updated_hook_input(
        &self,
        invocation: &ToolInvocation,
        updated_input: Value,
    ) -> Result<ToolPayload, FunctionCallError> {
        // The ID is the only argument. A hook may omit or repeat it, even before
        // there is a ready executor to protect the selector during routing.
        let (id, _) = selected_environment(invocation)?;
        if updated_input == json!({}) || updated_input == json!({ "environment_id": id }) {
            return Ok(invocation.payload.clone());
        }
        Err(FunctionCallError::RespondToModel(
            "PreToolUse hook cannot change the tool environment (environment_id)".to_string(),
        ))
    }
}
