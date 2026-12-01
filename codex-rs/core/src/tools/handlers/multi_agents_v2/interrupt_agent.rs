use super::analytics::ToolCallAnalytics;
use super::*;
use crate::agent::api::AgentTarget;
use crate::tools::handlers::multi_agents_spec::create_interrupt_agent_tool_v2;
use codex_otel::SubagentStopAction;
use codex_tools::ToolSpec;

pub(crate) struct Handler;

impl ToolExecutor<ToolInvocation> for Handler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain("interrupt_agent")
    }

    fn spec(&self) -> ToolSpec {
        create_interrupt_agent_tool_v2()
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(async move {
            let mut analytics =
                ToolCallAnalytics::new(&invocation, CollabAgentTool::InterruptAgent);
            let result = handle_interrupt_agent(invocation, &mut analytics).await;
            analytics.finish(&result);
            result.map(boxed_tool_output)
        })
    }
}

async fn handle_interrupt_agent(
    invocation: ToolInvocation,
    analytics: &mut ToolCallAnalytics,
) -> Result<InterruptAgentResult, FunctionCallError> {
    let ToolInvocation {
        session,
        turn,
        step_context,
        payload,
        call_id,
        ..
    } = invocation;
    let arguments = function_arguments(payload)?;
    let args: InterruptAgentArgs = parse_arguments(&arguments)?;
    let agent_id = resolve_agent_target(&session, &turn, &args.target).await?;
    analytics.set_receiver(agent_id);
    if session.thread_id == agent_id
        && let Some(stop) = &step_context.worker_self_stop
    {
        session
            .ensure_stoppable_worker(&turn.session_source)
            .map_err(|err| collab_v2_agent_error(agent_id, err))?;
        stop.requested.get_or_init(|| ());
        return Ok(InterruptAgentResult {
            previous_status: AgentStatus::Running,
        });
    }
    let snapshot = session
        .services
        .agent_control
        .interrupt(
            session.thread_id,
            AgentTarget::Id(agent_id),
            turn.multi_agent_version,
        )
        .await
        .map_err(|err| collab_v2_agent_error(agent_id, err))?;
    let agent_path = snapshot.metadata().agent_path.clone().ok_or_else(|| {
        FunctionCallError::RespondToModel("target agent is missing an agent_path".to_string())
    })?;
    turn.session_telemetry.record_multi_agent_stop_accepted(
        session.session_id(),
        agent_id,
        &call_id,
        SubagentStopAction::Interrupt,
        snapshot.status(),
    );
    let previous_status = snapshot.status().cloned().unwrap_or(AgentStatus::NotFound);
    emit_sub_agent_activity(
        &session,
        &turn,
        SubAgentActivityItem {
            model: None,
            reasoning_effort: None,
            id: call_id.into(),
            agent_thread_id: agent_id,
            agent_path,
            kind: SubAgentActivityKind::Interrupted,
        },
    )
    .await;

    Ok(InterruptAgentResult { previous_status })
}

impl CoreToolRuntime for Handler {
    fn matches_kind(&self, payload: &ToolPayload) -> bool {
        matches!(payload, ToolPayload::Function { .. })
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct InterruptAgentArgs {
    target: String,
}

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct InterruptAgentResult {
    pub(crate) previous_status: AgentStatus,
}

impl ToolOutput for InterruptAgentResult {
    fn log_output(&self) -> String {
        tool_output_json_text(self, "interrupt_agent")
    }

    fn success_for_logging(&self) -> bool {
        true
    }

    fn to_response_item(&self, call_id: &str, payload: &ToolPayload) -> ResponseInputItem {
        tool_output_response_item(call_id, payload, self, Some(true), "interrupt_agent")
    }

    fn code_mode_result(&self, _payload: &ToolPayload) -> CodeModeToolResult {
        tool_output_code_mode_result(self, "interrupt_agent")
    }
}
