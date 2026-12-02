//! Local identity lookups for startup, legacy context and session ownership checks.
//! These use the same local registry and thread manager as lifecycle operations.

use super::LocalAgentControl;
use super::LocalAgentRuntime;
use crate::agent::types::AgentMetadata;
use crate::session_prefix::format_subagent_context_line;
use crate::thread_manager::ThreadManagerState;
use codex_protocol::SessionId;
use codex_protocol::ThreadId;
use codex_protocol::error::AgentErrorContext;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::protocol::MultiAgentVersion;
use codex_protocol::protocol::SessionMeta;
use codex_thread_store::LoadThreadHistoryParams;
use codex_thread_store::ThreadStoreError;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;

impl LocalAgentControl {
    /// Validate ownership before V1 tools can interrupt, reload or operate on a target.
    pub(crate) async fn ensure_agent_in_session(&self, agent_id: ThreadId) -> CodexResult<()> {
        let owner = self
            .resolve_agent_session_id(agent_id, /*resumed_meta*/ None)
            .await?;
        if owner == Some(self.session_id()) {
            return Ok(());
        }
        Err(CodexErr::ThreadNotFound(agent_id))
    }

    /// Look up an agent's owning session, following parents for legacy self-ID metadata.
    /// Returns `None` when there is no live thread or saved metadata for the target itself.
    pub(crate) async fn resolve_agent_session_id(
        &self,
        agent_id: ThreadId,
        mut resumed_meta: Option<&SessionMeta>,
    ) -> CodexResult<Option<SessionId>> {
        let state = self.runtime.upgrade()?;
        let mut current = agent_id;
        let mut visited = HashSet::new();
        while visited.insert(current) {
            // Startup may have selected a rollout outside the store's lookup paths.
            let stored_meta;
            let meta = if let Some(meta) = resumed_meta.take() {
                meta
            } else if let Ok(thread) = state.get_thread(current).await {
                return Ok(Some(thread.session.session_id()));
            } else {
                stored_meta = match state
                    .thread_store
                    .read_session_meta(LoadThreadHistoryParams {
                        thread_id: current,
                        include_archived: true,
                    })
                    .await
                {
                    Ok(meta) => meta,
                    Err(ThreadStoreError::ThreadNotFound { thread_id })
                        if thread_id == agent_id && current == agent_id =>
                    {
                        return Ok(None);
                    }
                    Err(_) => return Err(CodexErr::ThreadNotFound(agent_id)),
                };
                &stored_meta
            };
            if meta.id != current {
                break;
            }
            let source_parent = meta.source.parent_thread_id();
            if meta.session_id != current.into()
                || matches!(
                    meta.multi_agent_version,
                    Some(MultiAgentVersion::Disabled | MultiAgentVersion::V2)
                )
                || (meta.source.is_non_root_agent() && source_parent.is_none())
            {
                return Ok(Some(meta.session_id));
            }
            // Before session_id was persisted, decoding defaults it to the thread's own ID.
            if meta
                .parent_thread_id
                .zip(source_parent)
                .is_some_and(|(stored, source)| stored != source)
            {
                break;
            }
            let Some(parent) = meta.parent_thread_id.or(source_parent) else {
                return Ok(Some(meta.session_id));
            };
            current = parent;
        }
        Err(CodexErr::ThreadNotFound(agent_id))
    }
}

impl LocalAgentRuntime {
    pub(crate) fn register_session_root(
        &self,
        current_thread_id: ThreadId,
        current_parent_thread_id: Option<ThreadId>,
    ) {
        if current_parent_thread_id.is_none() {
            self.registry.register_root_thread(current_thread_id);
        }
    }

    pub(crate) fn ensure_agent_known(&self, agent_id: ThreadId) -> CodexResult<AgentMetadata> {
        self.registry
            .agent_metadata_for_thread(agent_id)
            .ok_or_else(|| CodexErr::ThreadNotFound(agent_id))
    }

    pub(crate) async fn list_live_agent_subtree_thread_ids(
        &self,
        agent_id: ThreadId,
    ) -> CodexResult<Vec<ThreadId>> {
        let mut thread_ids = vec![agent_id];
        thread_ids.extend(self.live_thread_spawn_descendants(agent_id).await?);
        Ok(thread_ids)
    }

    pub(crate) async fn format_legacy_environment_context_subagents(
        &self,
        parent_thread_id: ThreadId,
    ) -> String {
        let Ok(agents) = self.open_thread_spawn_children(parent_thread_id).await else {
            return String::new();
        };
        agents
            .into_iter()
            .map(|(thread_id, metadata)| {
                let reference = metadata
                    .agent_path
                    .as_ref()
                    .map(|path| path.name().to_string())
                    .unwrap_or_else(|| thread_id.to_string());
                format_subagent_context_line(&reference, metadata.agent_nickname.as_deref())
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub(super) async fn open_thread_spawn_children(
        &self,
        parent_thread_id: ThreadId,
    ) -> CodexResult<Vec<(ThreadId, AgentMetadata)>> {
        let mut children_by_parent = self.live_thread_spawn_children().await?;
        Ok(children_by_parent
            .remove(&parent_thread_id)
            .unwrap_or_default())
    }

    pub(super) async fn live_thread_spawn_children(
        &self,
    ) -> CodexResult<HashMap<ThreadId, Vec<(ThreadId, AgentMetadata)>>> {
        let state = self.upgrade()?;
        let mut children_by_parent = HashMap::<ThreadId, Vec<(ThreadId, AgentMetadata)>>::new();

        for (parent_thread_id, child_thread_id) in state.list_live_thread_spawn_edges().await {
            children_by_parent
                .entry(parent_thread_id)
                .or_default()
                .push((
                    child_thread_id,
                    self.registry
                        .agent_metadata_for_thread(child_thread_id)
                        .unwrap_or(AgentMetadata {
                            agent_id: Some(child_thread_id),
                            ..Default::default()
                        }),
                ));
        }

        for children in children_by_parent.values_mut() {
            children.sort_by(|left, right| {
                left.1
                    .agent_path
                    .as_deref()
                    .unwrap_or_default()
                    .cmp(right.1.agent_path.as_deref().unwrap_or_default())
                    .then_with(|| left.0.to_string().cmp(&right.0.to_string()))
            });
        }

        Ok(children_by_parent)
    }

    pub(super) async fn live_thread_spawn_descendants(
        &self,
        root_thread_id: ThreadId,
    ) -> CodexResult<Vec<ThreadId>> {
        let mut children_by_parent = self.live_thread_spawn_children().await?;
        let mut descendants = Vec::new();
        let mut stack = children_by_parent
            .remove(&root_thread_id)
            .unwrap_or_default()
            .into_iter()
            .map(|(child_thread_id, _)| child_thread_id)
            .rev()
            .collect::<Vec<_>>();

        while let Some(thread_id) = stack.pop() {
            descendants.push(thread_id);
            if let Some(children) = children_by_parent.remove(&thread_id) {
                for (child_thread_id, _) in children.into_iter().rev() {
                    stack.push(child_thread_id);
                }
            }
        }

        Ok(descendants)
    }

    pub(in crate::agent) fn upgrade(&self) -> CodexResult<Arc<ThreadManagerState>> {
        self.manager.upgrade().ok_or_else(|| {
            CodexErr::UnsupportedOperation("thread manager dropped".to_string())
                .with_agent_context(AgentErrorContext::ManagerUnavailable)
        })
    }
}
