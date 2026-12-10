//! Owns dynamic tool jobs and their replies on the originating backend.
use super::App;
use crate::backend_id::BackendId;
use codex_app_server_client::AppServerReplyHandle;
use codex_app_server_protocol::DynamicToolCallResponse;
use tokio::task::JoinHandle;

pub(super) struct DynamicToolTask {
    pub(super) source: String,
    pub(super) generation: uuid::Uuid,
    pub(super) reply: AppServerReplyHandle,
    pub(super) task: Option<JoinHandle<()>>,
}

impl App {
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
        for (_, task) in self
            .threads
            .dynamic_tool_tasks
            .extract_if(|(backend, _), _| *backend == owner)
        {
            if let Some(job) = task.task {
                job.abort();
            }
        }
    }

    pub(super) fn queue_tool_reply(
        &self,
        task: DynamicToolTask,
        response: DynamicToolCallResponse,
    ) {
        if let Some(job) = task.task {
            job.abort();
        }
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
