//! Applies external interruption and stop requests to a registered agent without loading its runtime.
//!
//! An evicted worker is already idle. V3 reports a dead worker as an error.

use super::LocalAgentControl;
use crate::agent::api::AgentInfo;
use codex_protocol::AgentPath;
use codex_protocol::ThreadId;
use codex_protocol::error::CodexErr;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::protocol::MultiAgentVersion;
use codex_protocol::protocol::Op;

impl LocalAgentControl {
    /// Interrupts a spawned agent's current task, preserving the status observed before dispatch.
    pub(crate) async fn interrupt_spawned_agent(
        &self,
        caller: ThreadId,
        target: ThreadId,
        version: MultiAgentVersion,
    ) -> CodexResult<AgentInfo> {
        let receiver_agent = self.runtime.ensure_agent_known(target)?;
        if receiver_agent
            .agent_path
            .as_ref()
            .is_some_and(AgentPath::is_root)
        {
            return Err(CodexErr::UnsupportedOperation(
                "root is not a spawned agent".to_string(),
            ));
        }
        if target == caller {
            return Err(CodexErr::UnsupportedOperation(
                "an agent cannot interrupt itself; return your result and let the parent interrupt you if needed"
                    .to_string(),
            ));
        }
        receiver_agent.agent_path.as_ref().ok_or_else(|| {
            CodexErr::UnsupportedOperation("target agent is missing an agent_path".to_string())
        })?;
        let snapshot = self.inspect_agent(target).await?;
        let result = if version == MultiAgentVersion::V3 {
            self.stop_spawned_worker(target).await
        } else {
            self.interrupt_agent(target, Op::InterruptAgent)
                .await
                .map(drop)
        };
        match result {
            Ok(()) => {}
            Err(err) if matches!(err.details(), CodexErrorDetails::ThreadNotFound(_)) => {}
            Err(err)
                if version == MultiAgentVersion::V2
                    && matches!(err.details(), CodexErrorDetails::InternalAgentDied) => {}
            Err(err) => return Err(err),
        }
        Ok(snapshot)
    }

    async fn stop_spawned_worker(&self, target: ThreadId) -> CodexResult<()> {
        let state = self.runtime.upgrade()?;
        let thread = state.get_thread(target).await?;
        // Pin the registered worker through acknowledgement and dead-thread cleanup.
        // If eviction won, pinning returns ThreadNotFound and the worker is already idle.
        let _resident = self.runtime.pin_v2_residency(&thread).await?;
        let result = thread.stop_worker().await;
        self.handle_thread_request_result(&thread, &state, result)
            .await
    }
}
