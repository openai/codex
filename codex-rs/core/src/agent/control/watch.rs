//! Exposes local status changes as shared agent snapshots instead of Tokio receivers.
//! Subscriptions retain no runtime handle and preserve the watch channel's coalescing.

use super::LocalAgentControl;
use crate::CodexThread;
use crate::agent::api::AgentInfo;
use crate::agent::types::LiveAgent;
use codex_protocol::ThreadId;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use futures::StreamExt;
use futures::stream;
use futures::stream::BoxStream;
use std::sync::Arc;

/// An initial runtime snapshot followed by coalesced status changes. The stream ends
/// when that local runtime's status channel closes; it does not follow a later reload.
pub(crate) type StatusSubscription = BoxStream<'static, CodexResult<AgentInfo>>;

impl LocalAgentControl {
    pub(crate) async fn subscribe_status(
        &self,
        agent_id: ThreadId,
    ) -> CodexResult<StatusSubscription> {
        let manager = self.runtime.upgrade()?;
        let thread = manager.get_thread(agent_id).await?;
        Ok(self.subscribe_thread_status(thread).await)
    }

    pub(crate) async fn owned_live_thread(
        &self,
        agent_id: ThreadId,
    ) -> CodexResult<Arc<CodexThread>> {
        let thread = self.runtime.upgrade()?.get_thread(agent_id).await?;
        if thread.session.session_id() != self.session_id() {
            return Err(CodexErr::ThreadNotFound(agent_id));
        }
        Ok(thread)
    }

    pub(crate) async fn subscribe_thread_status(
        &self,
        thread: Arc<CodexThread>,
    ) -> StatusSubscription {
        let agent_id = thread.session.thread_id;
        // Subscribe before reading settings; mark the initial status seen only afterward.
        let mut receiver = thread.subscribe_status();
        let config = Box::new(thread.config_snapshot().await);
        let initial = LiveAgent {
            thread_id: agent_id,
            metadata: self.get_agent_metadata(agent_id).unwrap_or_default(),
            status: receiver.borrow_and_update().clone(),
        };
        let weak_thread = Arc::downgrade(&thread);
        let changes = stream::unfold(
            (receiver, initial.clone(), config.clone()),
            move |(mut receiver, mut snapshot, mut config)| {
                let weak_thread = weak_thread.clone();
                async move {
                    receiver.changed().await.ok()?;
                    snapshot.status = receiver.borrow_and_update().clone();
                    if let Some(thread) = weak_thread.upgrade() {
                        *config = thread.config_snapshot().await;
                    }
                    // A final status can outlive the runtime. Keep its last observed settings
                    // so removal from the manager does not hide an already-published update.
                    Some((
                        Ok(AgentInfo::Loaded {
                            agent: snapshot.clone(),
                            config: config.clone(),
                        }),
                        (receiver, snapshot, config),
                    ))
                }
            },
        );
        stream::once(async move {
            Ok(AgentInfo::Loaded {
                agent: initial,
                config,
            })
        })
        .chain(changes)
        .boxed()
    }
}
