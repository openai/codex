//! Coordination of one agent tree, independent of where its threads run.
//!
//! The trait and its requests use shared agent types and captured settings. Live threads
//! and turn contexts stay in the runtime. Implementations own membership, loading,
//! delivery and shared resources. These Rust contracts do not define a wire protocol.

use crate::agent::types::AgentExecutionGuard;
use crate::agent::types::AgentMessage;
use crate::agent::types::AgentMetadata;
use crate::agent::types::LiveAgent;
use crate::agent::types::MessageDeliveryMode;
use crate::agent::types::SpawnAgentOptions;
use crate::codex_thread::GuardianRootSnapshot;
use crate::codex_thread::ThreadConfigSnapshot;
use crate::config::Config;
use crate::rollout_budget::RolloutBudgetReminder;
use codex_protocol::AgentPath;
use codex_protocol::SessionId;
use codex_protocol::ThreadId;
use codex_protocol::error::Result;
use codex_protocol::protocol::AgentStatus;
use codex_protocol::protocol::CodexErrorInfo;
use codex_protocol::protocol::MultiAgentVersion;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::TokenUsage;
use codex_protocol::turn_input::TurnStartOptions;
use codex_rollout_trace::ThreadTraceContext;
use codex_tool_call_id::ToolCallId;
use codex_user_input::ResolvedUserInput;
use futures::future::BoxFuture;

// Keep dynamic dispatch a compile-time property of the contract.
const _: Option<&dyn AgentControl> = None;

/// Coordinates agent operations and shared state through a local or host backend.
///
/// Implementations preserve the existing wake modes and keep loading and delivery behind
/// complete operations. Successful delivery means accepted, not read by the model. The
/// local backend retains its current best-effort reporting and runtime observation policy;
/// remote ownership, retries and recovery are separate backend work.
/// Boxed Send futures allow callers to use `Arc<dyn AgentControl>`.
pub trait AgentControl: Send + Sync {
    /// Expose the account only when this controller actually owns native billing.
    /// External controllers keep their own ledger and need not provide a numeric read.
    fn native_rollout_budget(&self) -> Option<std::sync::Arc<crate::RolloutBudget>> {
        None
    }

    fn identity(&self) -> SessionId;

    /// Resolve an ID or a name relative to the caller's captured source, without loading.
    /// The local backend lazily registers callers with no parent before resolving, including
    /// for direct IDs. Keeping resolution separate preserves tool error and analytics ordering.
    fn resolve<'a>(
        &'a self,
        caller: ThreadId,
        parent: Option<ThreadId>,
        source: &'a SessionSource,
        target: &'a str,
    ) -> BoxFuture<'a, Result<ThreadId>>;

    /// Start a child and accept its initial input, returning its effective settings.
    /// Retain provisional-child ownership until this future returns its acceptance receipt.
    /// Once returned, caller cancellation does not retract the accepted child. Subsequent
    /// tool-result or transport publication belongs to the caller, outside this boundary.
    /// V2 snapshots resolve effort against captured startup metadata without changing the
    /// child's configured effort (for example, Ultra still enables proactive behavior).
    fn spawn(
        &self,
        request: SpawnRequest,
    ) -> BoxFuture<'_, Result<(LiveAgent, ThreadConfigSnapshot)>>;

    /// Resolve, reload if needed and accept input. Agent messages retain their attribution
    /// and wake mode: queue-only messages do not start work and follow-ups cannot target
    /// the root. Legacy user input can address loaded threads outside the agent registry.
    fn send(&self, request: SendRequest) -> BoxFuture<'_, Result<DeliveryReceipt>>;

    /// Take queued, non-turn-starting mail in order, without loading the recipient.
    /// This in-memory operation performs no I/O; returning transfers ownership to the caller.
    fn take_mailbox(&self, agent: ThreadId) -> Vec<crate::PendingAgentMessage>;

    /// Observe whether unread mail is available. Subscribe before the first read so
    /// arrivals cannot be missed; notifications do not consume mail or start a turn.
    fn watch_mailbox(&self, agent: ThreadId) -> tokio::sync::watch::Receiver<bool>;

    /// Load a recorded V2 child through its live immediate parent, without sending input.
    /// Implementations validate ownership and restore the child under the parent's current
    /// authority. Success makes the child available for attachment through its thread manager.
    fn ensure_child_loaded(&self, parent: ThreadId, child: ThreadId) -> BoxFuture<'_, Result<()>>;

    /// Stop current work and return the pre-interrupt snapshot.
    /// V2 and V3 reject root and self targets and treat known unloaded workers as
    /// already stopped. Other modes interrupt by ID.
    /// For a loaded worker, V3 waits for the interrupted turn to release its execution
    /// slot. Queued work can reclaim the slot immediately.
    fn interrupt(
        &self,
        caller: ThreadId,
        target: AgentTarget,
        version: MultiAgentVersion,
    ) -> BoxFuture<'_, Result<AgentInfo>>;

    /// List loaded agents using the caller's captured source to resolve a path prefix.
    /// The local backend lazily registers callers with no parent. Callers own formatting.
    fn list<'a>(
        &'a self,
        caller: ThreadId,
        parent: Option<ThreadId>,
        source: &'a SessionSource,
        path_prefix: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Vec<LiveAgent>>>;

    /// Known direct children for V2 model context, including unloaded agents. Loaded
    /// children come first, alphabetically within each group; an unknown parent yields none.
    /// This reads existing membership without registering the parent or loading children.
    fn child_agent_paths(&self, parent: ThreadId) -> BoxFuture<'_, Vec<AgentPath>>;

    /// Check capacity before accepting work. This advisory check does not reserve a slot.
    fn check_turn_admission(
        &self,
        version: MultiAgentVersion,
        source: &SessionSource,
    ) -> Result<()>;

    /// Track a turn's execution until its guard drops. Local admission keeps the existing
    /// separate capacity check and running count; it does not atomically reserve capacity.
    /// Root and non-V2 turns return no guard.
    fn admit_turn(
        &self,
        version: MultiAgentVersion,
        source: &SessionSource,
    ) -> Option<AgentExecutionGuard>;

    /// Account for one inference response, including compaction. Each call records usage;
    /// callers report it once. `SessionBudgetExceeded` means the usage was recorded and
    /// the shared budget is now exhausted.
    fn record_usage(&self, usage: Option<TokenUsage>, hook_units: f64)
    -> BoxFuture<'_, Result<()>>;

    /// Report completion activity and deliver results according to the worker's version.
    /// V3 workers send successful results explicitly. Local delivery is best effort.
    fn turn_finished<'a>(
        &'a self,
        outcome: AgentTurnOutcome,
        version: MultiAgentVersion,
        completed_response_id: Option<String>,
        trace: &'a ThreadTraceContext,
    ) -> BoxFuture<'a, ()>;

    /// Read the latest shared service tier for use at normal runtime config update points.
    fn service_tier(&self) -> Option<String>;

    /// Publish a shared setting synchronously with the runtime's root-owned config update.
    fn propagate_config_update(&self, update: AgentConfigUpdate);

    /// Read the existing bounded root evidence for a worker. The local backend returns
    /// `None` for the root, a non-V2 tree, or an unavailable root runtime.
    fn get_guardian_package(&self, agent: ThreadId) -> BoxFuture<'_, Option<GuardianRootSnapshot>>;

    fn pending_budget_reminder<'a>(
        &'a self,
        agent: ThreadId,
        window: &'a str,
    ) -> BoxFuture<'a, Option<RolloutBudgetReminder>>;

    /// Acknowledge only after inserting the reminder into the agent's history.
    fn mark_budget_reminder_delivered<'a>(
        &'a self,
        agent: ThreadId,
        window: &'a str,
        reminder: RolloutBudgetReminder,
    ) -> BoxFuture<'a, ()>;
}

/// References resolve relative to the registered caller. IDs retain each operation's
/// existing lookup policy, including legacy access to unregistered loaded threads.
#[derive(Clone, Debug)]
pub enum AgentTarget {
    Id(ThreadId),
    Reference(String),
}

/// Observes existing registry metadata and runtime snapshots without loading an agent.
/// A known identity survives unloading; unloaded does not mean completed. Missing agents
/// are operation errors, not loaded snapshots with `AgentStatus::NotFound`.
#[derive(Clone, Debug)]
pub enum AgentInfo {
    Loaded {
        agent: LiveAgent,
        config: Box<ThreadConfigSnapshot>,
    },
    /// Membership is known, but no runtime is loaded. Metadata identifies the known agent.
    Unloaded(AgentMetadata),
}

impl AgentInfo {
    pub fn metadata(&self) -> &AgentMetadata {
        match self {
            Self::Loaded { agent, .. } => &agent.metadata,
            Self::Unloaded(metadata) => metadata,
        }
    }

    pub fn status(&self) -> Option<&AgentStatus> {
        match self {
            Self::Loaded { agent, .. } => Some(&agent.status),
            Self::Unloaded(_) => None,
        }
    }
}

/// User input starts or steers a turn; agent messages retain their sender and wake mode.
pub enum AgentInput {
    UserInput(Vec<ResolvedUserInput>),
    Message {
        message: AgentMessage,
        mode: MessageDeliveryMode,
        /// Native tool invocation to link when the recipient commits this message to history.
        source_tool_call_id: Option<ToolCallId>,
        /// Response that dispatched work or sent a report to the direct parent.
        source_response_id: Option<String>,
    },
}

pub struct SpawnRequest {
    pub caller: ThreadId,
    pub config: Config,
    /// Spawning starts work; message input must use `TriggerTurn`.
    pub input: AgentInput,
    pub source: SessionSource,
    pub options: SpawnAgentOptions,
}

pub struct SendRequest {
    pub caller: ThreadId,
    pub target: AgentTarget,
    /// Captured caller settings used if the recipient must be restored.
    pub resume_config: Config,
    pub input: AgentInput,
    pub start_options: TurnStartOptions,
}

pub struct DeliveryReceipt {
    pub thread_id: ThreadId,
    /// Recipient identity captured during delivery, for activity and tool output.
    pub metadata: AgentMetadata,
    /// Acceptance identifier, not evidence that the recipient processed the input.
    pub submission_id: String,
}

#[derive(Clone)]
pub struct AgentTurnOutcome {
    pub thread_id: ThreadId,
    pub turn_id: String,
    pub source: SessionSource,
    pub parent_turn_id: Option<String>,
    pub initiating_agent_path: Option<AgentPath>,
    pub status: AgentStatus,
    /// Typed reason used to choose guidance in the parent notification.
    pub error_info: Option<CodexErrorInfo>,
}

/// Settings shared by the tree. A service tier of `None` restores the default tier.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentConfigUpdate {
    ServiceTier(Option<String>),
}
