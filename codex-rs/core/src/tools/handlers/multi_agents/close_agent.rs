use super::*;
use crate::tools::handlers::multi_agents_spec::create_close_agent_tool_v1;
use codex_otel::SubagentStopAction;
use codex_protocol::error::CodexErr;
use codex_tools::ToolSpec;

pub(crate) struct Handler;

impl ToolExecutor<ToolInvocation> for Handler {
    fn tool_name(&self) -> ToolName {
        ToolName::namespaced(MULTI_AGENT_V1_NAMESPACE, "close_agent")
    }

    fn spec(&self) -> ToolSpec {
        create_close_agent_tool_v1()
    }

    fn search_info(&self) -> Option<ToolSearchInfo> {
        multi_agent_tool_search_info(
            "close_agent close shutdown stop agent subagent thread status target",
            self.spec(),
        )
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(async move { handle_close_agent(invocation).await.map(boxed_tool_output) })
    }
}

async fn handle_close_agent(
    invocation: ToolInvocation,
) -> Result<CloseAgentResult, FunctionCallError> {
    let ToolInvocation {
        session,
        turn,
        payload,
        call_id,
        ..
    } = invocation;
    let arguments = function_arguments(payload)?;
    let args: CloseAgentArgs = parse_arguments(&arguments)?;
    let agent_id = parse_agent_id_target(&args.target)?;
    let local_agent_control = session
        .services
        .local_agent_runtime
        .control(session.session_id());
    let receiver_agent = local_agent_control.get_agent_metadata(agent_id);
    let owner = if receiver_agent.is_some() {
        local_agent_control
            .resolve_agent_session_id(agent_id, /*resumed_meta*/ None)
            .await
    } else {
        local_agent_control
            .owned_live_thread(agent_id)
            .await
            .map(|thread| Some(thread.session.session_id()))
    }
    .map_err(|err| collab_agent_error(agent_id, err))?;
    let close_unloaded = owner.is_none() && receiver_agent.is_some();
    if owner != Some(session.session_id()) && !close_unloaded {
        let error = CodexErr::ThreadNotFound(agent_id);
        return Err(collab_agent_error(agent_id, error));
    }
    let receiver_agent = receiver_agent.unwrap_or_default();
    session
        .emit_turn_item_started(
            &turn,
            &TurnItem::CollabAgentToolCall(CollabAgentToolCallItem {
                id: call_id.to_string(),
                tool: CollabAgentTool::CloseAgent,
                status: CollabAgentToolCallStatus::InProgress,
                sender_thread_id: session.thread_id,
                receiver_thread_ids: vec![agent_id],
                receiver_agents: Vec::new(),
                prompt: None,
                model: None,
                reasoning_effort: None,
                agents_states: Default::default(),
            }),
        )
        .await;
    let (previous_status, result) = if close_unloaded {
        let result = local_agent_control.close_unloaded_agent(agent_id).await;
        (AgentStatus::NotFound, result)
    } else {
        // Shutdown may remove the target before a descendant fails to close.
        let previous_status = match local_agent_control.owned_live_thread(agent_id).await {
            Ok(thread) => thread.agent_status().await,
            Err(_) => AgentStatus::NotFound,
        };
        let result = local_agent_control.close_agent(agent_id).await;
        (previous_status, result)
    };
    let (status, receiver_agent) = match &result {
        Ok(snapshot) => {
            if snapshot.metadata().agent_id.is_some()
                && agent_id != ThreadId::from(session.session_id())
            {
                turn.session_telemetry.record_multi_agent_stop_accepted(
                    session.session_id(),
                    agent_id,
                    &call_id,
                    SubagentStopAction::Close,
                    snapshot.status(),
                );
            }
            (
                snapshot.status().cloned().unwrap_or(AgentStatus::NotFound),
                snapshot.metadata().clone(),
            )
        }
        Err(_) => (previous_status, receiver_agent),
    };
    session
        .emit_turn_item_completed(
            &turn,
            TurnItem::CollabAgentToolCall(CollabAgentToolCallItem {
                id: call_id.into(),
                tool: CollabAgentTool::CloseAgent,
                status: collab_tool_call_status(&status, Some(agent_id)),
                sender_thread_id: session.thread_id,
                receiver_thread_ids: vec![agent_id],
                receiver_agents: vec![CollabAgentRef {
                    thread_id: agent_id,
                    agent_nickname: receiver_agent.agent_nickname,
                    agent_role: receiver_agent.agent_role,
                }],
                prompt: None,
                model: None,
                reasoning_effort: None,
                agents_states: [(agent_id, status.clone())].into_iter().collect(),
            }),
        )
        .await;
    result.map_err(|err| collab_agent_error(agent_id, err))?;

    Ok(CloseAgentResult {
        previous_status: status,
    })
}

impl CoreToolRuntime for Handler {
    fn matches_kind(&self, payload: &ToolPayload) -> bool {
        matches!(payload, ToolPayload::Function { .. })
    }
}

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct CloseAgentResult {
    pub(crate) previous_status: AgentStatus,
}

impl ToolOutput for CloseAgentResult {
    fn log_output(&self) -> String {
        tool_output_json_text(self, "close_agent")
    }

    fn success_for_logging(&self) -> bool {
        true
    }

    fn to_response_item(&self, call_id: &str, payload: &ToolPayload) -> ResponseInputItem {
        tool_output_response_item(call_id, payload, self, Some(true), "close_agent")
    }

    fn code_mode_result(&self, _payload: &ToolPayload) -> CodeModeToolResult {
        tool_output_code_mode_result(self, "close_agent")
    }
}

#[derive(Debug, Deserialize)]
struct CloseAgentArgs {
    target: String,
}
