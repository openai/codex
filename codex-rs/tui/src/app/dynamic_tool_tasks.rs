//! Owns dynamic tool jobs and their replies on the originating backend.
use super::App;
use crate::app_server_session::AppServerSession;
use crate::app_server_session::is_history_pagination_unsupported;
use crate::backend_id::BackendId;
use codex_app_server_client::AppServerReplyHandle;
use codex_app_server_client::TypedRequestError;
use codex_app_server_protocol::DynamicToolCallParams;
use codex_app_server_protocol::DynamicToolCallResponse;
use codex_app_server_protocol::DynamicToolCallStatus;
use codex_app_server_protocol::ServerNotification;
use codex_app_server_protocol::ThreadItemPayload;
use codex_app_server_protocol::TurnItemsView;
use codex_app_server_protocol::TurnStatus;
use codex_protocol::ThreadId;
use tokio::sync::oneshot;
use tokio_util::task::AbortOnDropHandle;

pub(super) struct DeferredTool {
    // Keep checking cancellation even after the recovery read has started.
    turn_id: String,
    call_id: String,
    resume: Option<oneshot::Sender<()>>,
}

impl DeferredTool {
    pub(super) fn wait_for_archive(
        server: &AppServerSession,
        source: ThreadId,
        params: &DynamicToolCallParams,
    ) -> (Self, impl Future<Output = bool> + use<>) {
        let (resume, ready) = oneshot::channel();
        let held = Self {
            turn_id: params.turn_id.clone(),
            call_id: params.call_id.clone(),
            resume: Some(resume),
        };
        let mut server = server.request_view();
        let (turn_id, call_id) = (params.turn_id.clone(), params.call_id.clone());
        // A server cancellation can still be queued when the archive result arrives.
        let latest = async move {
            ready.await.ok()?;
            if server.supports_paginated_history() {
                let view = TurnItemsView::Full;
                let page = server.thread_turns_page_with_view(
                    source, /*cursor*/ None, /*limit*/ 1, view,
                );
                match page.await {
                    Ok(page) => return page.data.into_iter().next(),
                    Err(err) => match err.downcast_ref() {
                        Some(TypedRequestError::Server { source, .. })
                            if is_history_pagination_unsupported(source) => {}
                        _ => return None,
                    },
                }
            }
            let thread = server.thread_read(source, /*include_turns*/ true).await;
            thread.ok()?.turns.pop()
        };
        let wait = async move {
            latest.await.is_some_and(|turn| {
                turn.id == turn_id
                    && turn.status == TurnStatus::InProgress
                    && !turn.item_payloads().any(|item| {
                        matches!(
                            item,
                            ThreadItemPayload::DynamicToolCall { id, status, .. }
                                if id == &call_id && *status != DynamicToolCallStatus::InProgress
                        )
                    })
            })
        };
        (held, wait)
    }
}

pub(super) struct DynamicToolTask {
    pub(super) source: String,
    /// Only a still-pending call may start after its source survives an archive.
    pub(super) deferred: Option<DeferredTool>,
    pub(super) generation: uuid::Uuid,
    pub(super) reply: AppServerReplyHandle,
    pub(super) task: Option<AbortOnDropHandle<()>>,
}

impl App {
    /// Turn transitions can cancel a server callback without a request-resolved event.
    pub(super) fn cancel_stale_tools(&mut self, owner: BackendId, event: &ServerNotification) {
        let tasks = &mut self.threads.dynamic_tool_tasks;
        let mut cancel = |source: &str, stale: &dyn Fn(&DeferredTool) -> bool| {
            tasks.retain(|(backend, _), task| {
                *backend != owner
                    || task.source != source
                    || !task.deferred.as_ref().is_some_and(stale)
            });
        };
        match event {
            ServerNotification::ServerRequestResolved(n) => {
                tasks.remove(&(owner, n.request_id.clone()));
            }
            ServerNotification::TurnStarted(n) => {
                cancel(&n.thread_id, &|held| n.turn.id != held.turn_id)
            }
            ServerNotification::TurnCompleted(n) => {
                cancel(&n.thread_id, &|held| n.turn.id == held.turn_id)
            }
            ServerNotification::ItemCompleted(n) => {
                if let ThreadItemPayload::DynamicToolCall { id, .. } = &n.item.payload {
                    cancel(&n.thread_id, &|held| {
                        n.turn_id == held.turn_id && id == &held.call_id
                    });
                }
            }
            ServerNotification::ThreadClosed(n) => cancel(&n.thread_id, &|_| true),
            ServerNotification::ThreadArchived(n) => cancel(&n.thread_id, &|_| true),
            ServerNotification::ThreadDeleted(n) => cancel(&n.thread_id, &|_| true),
            _ => {}
        }
    }

    /// A second subtree archive may still cover a surviving task.
    pub(super) fn resume_tools_after_archive(&mut self, owner: BackendId) {
        let overview = &self.threads.overview;
        for ((backend, _), task) in &mut self.threads.dynamic_tool_tasks {
            if *backend == owner
                && let Some(held) = &mut task.deferred
                && let Ok(id) = ThreadId::from_string(&task.source)
                && !overview.archive_blocks_work(owner.thread(id))
                && let Some(resume) = held.resume.take()
            {
                let _ = resume.send(());
            }
        }
    }

    pub(super) fn backend_completion_sender(
        &mut self,
        owner: BackendId,
    ) -> crate::app_event_sender::AppEventSender {
        #[cfg(test)]
        if self.backend_event_generations.is_empty() {
            return self.app_event_tx.for_backend(owner);
        }
        let generation = *self
            .backend_event_generations
            .entry(owner)
            .or_insert_with(uuid::Uuid::new_v4);
        self.saved_openings.tx.for_connection(owner, generation)
    }

    pub(super) fn accept_backend_completion(
        &self,
        event: crate::app_event::AppEvent,
    ) -> Option<crate::app_event::AppEvent> {
        match event {
            crate::app_event::AppEvent::BackendCompletion {
                backend_id,
                generation,
                event,
            } if self.backend_event_generations.get(&backend_id) == Some(&generation) => {
                Some(*event)
            }
            crate::app_event::AppEvent::BackendCompletion { .. } => None,
            event => Some(event),
        }
    }

    pub(super) fn cancel_dynamic_tools_for_backend(&mut self, owner: BackendId) {
        self.backend_event_generations.remove(&owner);
        self.interrupt_thread_renames(owner);
        self.threads
            .dynamic_tool_tasks
            .retain(|(backend, _), _| *backend != owner);
    }

    pub(super) fn queue_tool_reply(
        &self,
        task: DynamicToolTask,
        response: DynamicToolCallResponse,
    ) {
        drop(task.task);
        let pending = self.cloud_title_shutdown.subscribe();
        tokio::spawn(async move {
            resolve_dynamic_tool_reply(task.reply, response).await;
            drop(pending);
        });
    }
}

pub(super) async fn resolve_dynamic_tool_reply(
    reply: AppServerReplyHandle,
    response: DynamicToolCallResponse,
) {
    match serde_json::to_value(response) {
        Ok(result) => {
            if let Err(error) = reply.resolve(result).await {
                tracing::warn!(%error, "failed to reply to dynamic tool call");
            }
        }
        Err(error) => tracing::warn!(%error, "failed to serialize dynamic tool response"),
    }
}
