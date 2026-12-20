use super::request_user_input_spec::AsyncUserToolNamespace;
use super::request_user_input_spec::SEND_MESSAGE_TO_USER_ASYNC_TOOL_NAME as TOOL_NAME;
use crate::function_tool::FunctionCallError;
use crate::tools::context::FunctionToolOutput;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::handlers::parse_arguments;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;
use codex_protocol::items::AgentMessageContent;
use codex_protocol::items::AgentMessageDelivery;
use codex_protocol::items::AgentMessageItem;
use codex_protocol::items::TurnItem;
use codex_protocol::models::MessagePhase;
use codex_protocol::openai_models::ToolMessage;
use codex_tools::JsonSchema;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use codex_tools::with_catalog_tool_message;
use serde::Deserialize;
use std::collections::BTreeMap;
pub struct SendMessageToUserAsyncHandler {
    namespace: AsyncUserToolNamespace,
    spec: ToolSpec,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SendMessageToUserAsyncArgs {
    message: String,
}

impl SendMessageToUserAsyncHandler {
    pub(in crate::tools) fn parse_message(
        payload: &ToolPayload,
    ) -> Result<String, FunctionCallError> {
        let ToolPayload::Function { arguments } = payload else {
            return Err(FunctionCallError::RespondToModel(format!(
                "{TOOL_NAME} handler received unsupported payload"
            )));
        };
        let args: SendMessageToUserAsyncArgs = parse_arguments(arguments)?;
        let message = args.message.trim();
        if message.is_empty() {
            return Err(FunctionCallError::RespondToModel(
                "message must not be empty".to_string(),
            ));
        }
        Ok(message.to_owned())
    }

    pub(in crate::tools) fn new(
        namespace: AsyncUserToolNamespace,
        messages: Option<&ToolMessage>,
    ) -> Self {
        let properties = BTreeMap::from([(
            "message".to_string(),
            JsonSchema::string(Some(
                "The concise question or update to send to the user.".to_string(),
            )),
        )]);

        let tool = ResponsesApiTool {
            name: TOOL_NAME.to_string(),
            description: "Send a concise message that needs the user's attention during ongoing work. The tool returns immediately without ending the turn or waiting for a reply; any reply arrives asynchronously as a new user message. Use this tool to report a critical blocker or a finding that may change the task's direction, or to answer a user question or status request received while work is still in progress. Use this tool when a message needs the user's immediate attention; use commentary for routine progress and intermediate context. Use clear formatting, such as bolding questions, to make requests easy to notice and answer."
                .to_string(),
            strict: false,
            defer_loading: None,
            parameters: JsonSchema::object(
                properties,
                Some(vec!["message".to_string()]),
                /*additional_properties*/ Some(false.into()),
            ),
            output_schema: None,
        };
        Self {
            namespace,
            spec: namespace.spec(with_catalog_tool_message(tool, messages)),
        }
    }
}

impl ToolExecutor<ToolInvocation> for SendMessageToUserAsyncHandler {
    fn tool_name(&self) -> ToolName {
        self.namespace.tool_name(TOOL_NAME)
    }

    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(async move {
            let ToolInvocation {
                session,
                step_context,
                call_id,
                payload,
                ..
            } = invocation;
            let turn = step_context.turn.clone();
            let message = Self::parse_message(&payload)?;

            let item = TurnItem::AgentMessage(AgentMessageItem {
                file_environment: step_context.environments.message_file_environment(),
                moderation: None,
                id: call_id.into(),
                content: vec![AgentMessageContent::Text { text: message }],
                phase: Some(MessagePhase::FinalAnswer),
                memory_citation: None,
                delivery: Some(AgentMessageDelivery::Async),
                questions: None,
                content_format: None,
                rendering: None,
            });
            session.emit_turn_item_started(turn.as_ref(), &item).await;
            session.emit_turn_item_completed(turn.as_ref(), item).await;

            Ok(boxed_tool_output(FunctionToolOutput::from_text(
                r#"{"accepted":true}"#.to_string(),
                /*success*/ Some(true),
            )))
        })
    }
}

impl CoreToolRuntime for SendMessageToUserAsyncHandler {
    fn is_builtin_control_tool(&self) -> bool {
        true
    }
}
