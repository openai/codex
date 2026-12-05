//! Owns a provisional child until the spawn result can be returned without yielding.
//! Graph publication stays owned through cancellation and settles before cleanup closes its edge.

use super::AgentTreeMembership;
use super::residency::V2ResidencySlot;
use crate::thread_manager::ThreadManagerState;
use crate::thread_manager::thread_store_error_kind;
use codex_agent_graph_store::AgentGraphStoreError;
use codex_agent_graph_store::ThreadSpawnEdgeStatus;
use codex_protocol::ThreadId;
use codex_protocol::error::CodexErrKind;
use codex_protocol::error::Result as CodexResult;
use codex_thread_store::ThreadStoreError;
use std::sync::Arc;
use tokio::task::JoinHandle;
use tracing::warn;

pub(in crate::agent) enum SpawnOwner {
    Local(Option<V2ResidencySlot>),
    Host,
}

pub(in crate::agent) struct PendingSpawn {
    state: Arc<ThreadManagerState>,
    pending: Option<(ThreadId, AgentTreeMembership, SpawnOwner)>,
    edge_write: Option<JoinHandle<CodexResult<bool>>>,
    close_spawn_edge: bool,
}

impl PendingSpawn {
    pub(in crate::agent) fn new(
        state: Arc<ThreadManagerState>,
        child: ThreadId,
        membership: AgentTreeMembership,
        owner: SpawnOwner,
    ) -> Self {
        Self {
            state,
            pending: Some((child, membership, owner)),
            edge_write: None,
            close_spawn_edge: false,
        }
    }

    pub(super) fn set_edge_write(&mut self, edge_write: JoinHandle<CodexResult<bool>>) {
        self.edge_write = Some(edge_write);
    }

    pub(super) async fn wait_for_edge(&mut self) -> CodexResult<()> {
        let Some(edge_write) = self.edge_write.as_mut() else {
            return Ok(());
        };
        // Keep ownership while waiting, then clear the completed handle before returning errors.
        let result = edge_write.await;
        self.edge_write = None;
        // An error may follow a committed write; only an explicit skip rules it out.
        self.close_spawn_edge = !matches!(&result, Ok(Ok(false)));
        result??;
        Ok(())
    }

    pub(in crate::agent) fn disarm(mut self) -> AgentTreeMembership {
        let Some((_child, membership, owner)) = self.pending.take() else {
            unreachable!("pending spawn must own agent-tree membership");
        };
        if let SpawnOwner::Local(Some(slot)) = owner {
            slot.commit();
        }
        membership
    }
}

impl Drop for PendingSpawn {
    fn drop(&mut self) {
        let Some((child, membership, owner)) = self.pending.take() else {
            return;
        };
        let state = Arc::clone(&self.state);
        let teardown = membership.into_teardown_guard("child_spawn_cleanup", Some(child));
        let edge_write = self.edge_write.take();
        let close_spawn_edge = self.close_spawn_edge;
        drop(tokio::spawn(async move {
            if let Some(thread) = state.remove_thread(&child).await {
                if let Err(error) = thread.shutdown_and_wait().await {
                    teardown
                        .record_shutdown_failure("stop_child", CodexErrKind::from(&error).into());
                    warn!("failed to stop cancelled child spawn: {error}");
                }
                if let Some(live_thread) = thread.session.live_thread() {
                    match live_thread.discard().await {
                        Ok(()) | Err(ThreadStoreError::ThreadNotFound { .. }) => {}
                        Err(error) => {
                            teardown.record_shutdown_failure(
                                "discard_child_persistence",
                                thread_store_error_kind(&error),
                            );
                            warn!("failed to discard cancelled child spawn: {error}");
                        }
                    }
                }
            }
            // A pending Open write must finish before cleanup writes Closed.
            let close_spawn_edge = match edge_write {
                Some(edge_write) => !matches!(edge_write.await, Ok(Ok(false))),
                None => close_spawn_edge,
            };
            if matches!(owner, SpawnOwner::Local(_))
                && close_spawn_edge
                && let Some(store) = state.agent_graph_store()
                && let Err(error) = store
                    .set_thread_spawn_edge_status(child, ThreadSpawnEdgeStatus::Closed)
                    .await
            {
                let error_kind = match &error {
                    AgentGraphStoreError::InvalidRequest { .. } => {
                        "agent_graph_store_invalid_request"
                    }
                    AgentGraphStoreError::Internal { .. } => "agent_graph_store_internal",
                };
                teardown.record_shutdown_failure("close_spawn_edge", error_kind);
                warn!("failed to close cancelled child spawn edge: {error}");
            }
            // A cancelled child still occupies its slot until cleanup finishes.
            drop(owner);
            teardown.complete();
        }));
    }
}
