//! Connects host-owned turn capacity to Core task lifetimes.

use crate::agent::types::AgentExecutionGuard;
use codex_protocol::ThreadId;
use codex_protocol::error::Result;
use futures::future::BoxFuture;
use std::num::NonZeroUsize;

/// Identifies the execution for which Core requests host capacity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentTurnAdmissionRequest {
    pub thread_id: ThreadId,
    pub turn_id: String,
}

/// Acquires host-owned capacity before each configured runtime task executes, including roots.
///
/// Select host ownership and install this provider before thread startup finishes. Return
/// `AgentLimitReached` when capacity is exhausted rather than waiting for a slot.
/// Cancellation drops the acquisition future. Errors fail the attempted turn
/// without falling back to Local admission. The returned guard releases or arranges
/// release of capacity when Core ends the task.
/// A submitted turn can be denied after its input was accepted. Core records that
/// input and reports the error through the ordinary turn lifecycle.
/// Hosts own remote retries, abandoned acquisitions and worker-loss recovery.
/// Default hosted roles advertise `multi_agent_v2.max_concurrent_threads_per_session`.
/// Hosts should set it to their admission limit or override the role text.
pub trait AgentTurnAdmission: Send + Sync {
    fn admit_turn(
        &self,
        request: AgentTurnAdmissionRequest,
    ) -> BoxFuture<'_, Result<AgentExecutionGuard>>;

    /// Expose the session limit to any thread allowed to observe it.
    /// Read access alone never authorizes a change.
    fn concurrency_limit(&self) -> Option<&dyn AgentConcurrencyLimit> {
        None
    }
}

/// Session-wide worker capacity, excluding the lead. Only explicit settings
/// requests read this value. Normal turns continue to use `admit_turn`.
pub trait AgentConcurrencyLimit: Send + Sync {
    /// Return None until the host initializes its session from the startup config.
    fn current(&self) -> BoxFuture<'_, Result<Option<usize>>>;

    /// Last observed subagent count for role instructions. Return None only
    /// before a limit is known. Refresh it before a successful read or
    /// increase returns. Never use the cached value to admit a turn.
    fn last_known(&self) -> Option<usize>;

    /// Whether this thread may propose and commit increases.
    fn can_increase(&self) -> bool;

    /// Commit a user-confirmed increase if the limit still matches the value
    /// shown in the form. If the host has no limit yet, `expected` is the startup
    /// limit and the increase initializes the session. If initialization raced
    /// the form, compare against the initialized limit instead. The next
    /// admission must observe a successful change.
    fn increase(&self, expected: usize, requested: NonZeroUsize) -> BoxFuture<'_, Result<()>>;
}
