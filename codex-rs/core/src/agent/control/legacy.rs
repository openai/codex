use super::*;
use crate::agent::api::AgentInfo;
use codex_protocol::error::CodexErrorDetails;
use codex_thread_store::PersistContext;
use codex_thread_store::ThreadStoreError;

impl LocalAgentControl {
    /// Submit a shutdown request for a live agent without marking it explicitly closed in
    /// persisted spawn-edge state.
    #[cfg(test)]
    pub(crate) async fn shutdown_live_agent(&self, agent_id: ThreadId) -> CodexResult<String> {
        let state = self.runtime.upgrade()?;
        let thread = state.get_thread(agent_id).await?;
        self.shutdown_live_thread(&state, &thread).await
    }

    async fn shutdown_live_thread(
        &self,
        state: &ThreadManagerState,
        thread: &Arc<CodexThread>,
    ) -> CodexResult<String> {
        let agent_id = thread.session.thread_id;
        thread
            .session
            .ensure_rollout_materialized(PersistContext::Standard)
            .await;
        if let Some(live_thread) = thread.session.live_thread() {
            match live_thread.flush().await {
                Ok(()) => {}
                // Flush can also report missing metadata while a writer is still live.
                Err(ThreadStoreError::ThreadNotFound { thread_id })
                    if thread_id == agent_id
                        && (matches!(
                            live_thread.local_rollout_path().await,
                            Err(ThreadStoreError::ThreadNotFound { .. })
                        ) || !thread.is_running()) => {}
                Err(err) => return Err(std::io::Error::other(err).into()),
            }
        }
        let result = if matches!(thread.agent_status().await, AgentStatus::Shutdown) {
            Ok(String::new())
        } else {
            state
                .send_pinned_op(
                    thread,
                    Op::Shutdown {},
                    /*parent_turn_id*/ None,
                    /*root_turn_id*/ None,
                    /*residency_guard*/ None,
                    /*message_delivery*/ None,
                )
                .await
        };
        thread.wait_until_terminated().await;
        let _ = state.remove_thread_if_matches(&agent_id, thread).await;
        let threads = state.threads.read().await;
        if threads.get(&agent_id).is_none_or(|thread| {
            !Arc::ptr_eq(
                &self.runtime.registry,
                &thread.session.services.local_agent_runtime.registry,
            )
        }) {
            self.release_agent_registration(agent_id);
        }
        result
    }

    fn release_agent_registration(&self, agent_id: ThreadId) {
        self.forget_v2_residency(agent_id);
        self.runtime.registry.release_spawned_thread(agent_id);
        self.runtime.mailboxes.remove(agent_id);
    }

    /// Mark `agent_id` as explicitly closed in persisted spawn-edge state, then shut down the
    /// agent and any live descendants reached from the in-memory tree.
    pub(crate) async fn close_agent(&self, agent_id: ThreadId) -> CodexResult<AgentInfo> {
        let state = self.runtime.upgrade()?;
        let metadata = self.get_agent_metadata(agent_id);
        let known_agent = metadata.is_some();
        let (snapshot, thread) = match state.get_thread(agent_id).await {
            Ok(thread) => {
                if thread.session.session_id() != self.session_id() {
                    return Err(CodexErr::ThreadNotFound(agent_id));
                }
                let agent = LiveAgent {
                    thread_id: agent_id,
                    metadata: metadata.unwrap_or_default(),
                    status: thread.agent_status().await,
                };
                let config = Box::new(thread.config_snapshot().await);
                if !config.ephemeral
                    && let Some(agent_graph_store) = state.agent_graph_store()
                    && let Err(err) = agent_graph_store
                        .set_thread_spawn_edge_status(
                            agent_id,
                            codex_agent_graph_store::ThreadSpawnEdgeStatus::Closed,
                        )
                        .await
                {
                    warn!("failed to persist thread-spawn edge status for {agent_id}: {err}");
                }
                (AgentInfo::Loaded { agent, config }, Some(thread))
            }
            Err(err)
                if known_agent && matches!(err.details(), CodexErrorDetails::ThreadNotFound(_)) =>
            {
                if let Some(agent_graph_store) = state.agent_graph_store()
                    && let Err(err) = agent_graph_store
                        .set_thread_spawn_edge_status(
                            agent_id,
                            codex_agent_graph_store::ThreadSpawnEdgeStatus::Closed,
                        )
                        .await
                {
                    return Err(CodexErr::Fatal(format!(
                        "failed to persist stale thread-spawn edge status for {agent_id}: {err}"
                    )));
                }
                (AgentInfo::Unloaded(metadata.unwrap_or_default()), None)
            }
            Err(err) => return Err(err),
        };
        let descendant_ids = self.runtime.live_thread_spawn_descendants(agent_id).await?;
        let result = if let Some(thread) = thread {
            self.shutdown_live_thread(&state, &thread).await.map(drop)
        } else {
            let threads = state.threads.read().await;
            if !threads.contains_key(&agent_id) {
                self.release_agent_registration(agent_id);
            }
            Ok(())
        };
        self.shutdown_descendants(descendant_ids).await?;
        match result {
            Err(err)
                if known_agent
                    && matches!(
                        err.details(),
                        CodexErrorDetails::ThreadNotFound(_) | CodexErrorDetails::InternalAgentDied
                    ) =>
            {
                Ok(snapshot)
            }
            result => result.map(|_| snapshot),
        }
    }

    /// Release an unloaded agent's slot and close any live descendants it owns.
    pub(crate) async fn close_unloaded_agent(&self, agent_id: ThreadId) -> CodexResult<AgentInfo> {
        let descendant_ids = self.runtime.live_thread_spawn_descendants(agent_id).await?;
        let state = self.runtime.upgrade()?;
        let metadata = self.runtime.ensure_agent_known(agent_id)?;
        {
            let threads = state.threads.read().await;
            if threads.contains_key(&agent_id) {
                return Err(CodexErr::ThreadNotFound(agent_id));
            }
            self.release_agent_registration(agent_id);
        }
        self.shutdown_descendants(descendant_ids).await?;
        Ok(AgentInfo::Unloaded(metadata))
    }

    /// Shut down `agent_id` and any live descendants reachable from the in-memory spawn tree.
    #[cfg(test)]
    pub(crate) async fn shutdown_agent_tree(&self, agent_id: ThreadId) -> CodexResult<String> {
        let descendant_ids = self.runtime.live_thread_spawn_descendants(agent_id).await?;
        let result = self.shutdown_live_agent(agent_id).await;
        self.shutdown_descendants(descendant_ids).await?;
        result
    }

    pub(super) async fn shutdown_descendants(&self, ids: Vec<ThreadId>) -> CodexResult<()> {
        let state = self.runtime.upgrade()?;
        for descendant_id in ids {
            let thread = match state.threads.read().await.get(&descendant_id) {
                Some(thread)
                    if !thread.session_source().is_internal()
                        && thread.session.session_id() == self.session_id() =>
                {
                    Arc::clone(thread)
                }
                Some(_) => continue,
                None => {
                    // The app-server may have unloaded this runtime. Drop its slot in this tree.
                    self.release_agent_registration(descendant_id);
                    continue;
                }
            };
            match self.shutdown_live_thread(&state, &thread).await {
                Ok(_) => {}
                Err(err)
                    if matches!(
                        err.details(),
                        CodexErrorDetails::ThreadNotFound(_) | CodexErrorDetails::InternalAgentDied
                    ) => {}
                Err(err) => return Err(err),
            }
        }
        Ok(())
    }
}
