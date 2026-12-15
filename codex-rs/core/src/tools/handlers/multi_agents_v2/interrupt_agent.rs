use super::analytics::ToolCallAnalytics;
use super::*;
use crate::agent::api::AgentTarget;
use crate::tools::context::FunctionToolOutput;
use crate::tools::handlers::multi_agents_spec::create_interrupt_agent_tool_v2;
use crate::tools::handlers::multi_agents_spec::create_stop_agent_tool;
use codex_otel::SubagentStopAction;
use codex_tools::ToolSpec;

#[derive(Clone, Copy)]
pub(crate) enum Handler {
    Interrupt,
    Stop,
}

impl Handler {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Interrupt => "interrupt_agent",
            Self::Stop => "stop_agent",
        }
    }
}

impl ToolExecutor<ToolInvocation> for Handler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain(self.name())
    }

    fn spec(&self) -> ToolSpec {
        match self {
            Self::Interrupt => create_interrupt_agent_tool_v2(),
            Self::Stop => create_stop_agent_tool(),
        }
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(async move {
            let tool = match self {
                Self::Interrupt => CollabAgentTool::InterruptAgent,
                Self::Stop => CollabAgentTool::CloseAgent,
            };
            let mut analytics = ToolCallAnalytics::new(&invocation, tool);
            let result = handle_interrupt_agent(*self, invocation, &mut analytics).await;
            analytics.finish(&result);
            result
        })
    }
}

async fn handle_interrupt_agent(
    action: Handler,
    invocation: ToolInvocation,
    analytics: &mut ToolCallAnalytics,
) -> Result<Box<dyn ToolOutput>, FunctionCallError> {
    let ToolInvocation {
        session,
        step_context,
        payload,
        call_id,
        ..
    } = invocation;
    let turn = step_context.turn.clone();
    let arguments = function_arguments(payload)?;
    let args: InterruptAgentArgs = parse_arguments(&arguments)?;
    let agent_id = resolve_agent_target(&session, &turn, &args.target).await?;
    analytics.set_receiver(agent_id);
    let accepted = |status: Option<&AgentStatus>| {
        turn.session_telemetry.record_multi_agent_stop_accepted(
            session.session_id(),
            agent_id,
            &call_id,
            match action {
                Handler::Interrupt => SubagentStopAction::Interrupt,
                Handler::Stop => SubagentStopAction::Stop,
            },
            status,
        );
        match action {
            Handler::Interrupt => agent_tool_output(
                action.name(),
                InterruptAgentResult {
                    previous_status: status.cloned().unwrap_or(AgentStatus::NotFound),
                },
            ),
            Handler::Stop => {
                boxed_tool_output(FunctionToolOutput::from_text(String::new(), Some(true)))
            }
        }
    };
    if matches!(action, Handler::Stop)
        && session.thread_id == agent_id
        && let Some(stop) = &step_context.worker_self_stop
    {
        session
            .ensure_stoppable_worker(&turn.session_source)
            .map_err(|err| collab_v2_agent_error(agent_id, err))?;
        stop.requested.get_or_init(|| ());
        return Ok(accepted(Some(&AgentStatus::Running)));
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
    let output = accepted(snapshot.status());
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

    Ok(output)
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
