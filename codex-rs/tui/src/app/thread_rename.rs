//! Shares one queue between the command center and /rename for each backend thread.

use super::App;
use crate::app_event::AppEvent;
use crate::app_server_session::AppServerSession;
use crate::backend_id::BackendId;
use crate::backend_id::ThreadKey;
use crate::reactive::edits::Edits;
use crate::reactive::edits::Saved;
use codex_app_server_client::AppServerEvent;
use codex_app_server_protocol::ServerNotification;
use codex_app_server_protocol::ThreadNameUpdatedNotification;
use codex_protocol::ThreadId;

#[derive(Clone, Copy)]
pub(super) enum RenameOrigin {
    Chat,
    // Submitting can itself move selection if a filter now hides the renamed task.
    Overview { selection: Option<ThreadId> },
}

pub(super) fn name_update(id: ThreadId, thread_name: Option<String>) -> ServerNotification {
    ServerNotification::ThreadNameUpdated(ThreadNameUpdatedNotification {
        thread_id: id.to_string(),
        thread_name,
    })
}

impl App {
    pub(super) async fn observe_rename(
        &mut self,
        owner: BackendId,
        event: &AppServerEvent,
    ) -> bool {
        if let AppServerEvent::ServerNotification(n) = event
            && let ServerNotification::ThreadNameUpdated(update) = n.as_ref()
            && let Ok(id) = ThreadId::from_string(&update.thread_id)
            && self.backend_registry.owner(id) == Some(owner)
            && let Some((_, edits)) = self.threads.renames.get_mut(&owner.thread(id))
        {
            edits.observe(update.thread_name.clone());
            let confirmed = edits.confirmed().cloned();
            self.remember_name(owner.thread(id), confirmed).await;
            return true;
        }
        false
    }

    /// Reapply UI-owned edits after replaying older server metadata.
    pub(super) fn restore_thread_rename(&mut self) {
        let Some(id) = self.chat_widget.thread_id() else {
            return;
        };
        let key = self.thread_view_key(id);
        if let Some((_, edits)) = self.threads.renames.get(&key) {
            let name = edits.value().cloned();
            self.chat_widget.display_thread_name(id, name);
        }
        if let Some(error) = self.threads.rename_errors.remove(&key) {
            self.chat_widget.add_error_message(error);
        }
    }

    pub(super) fn rename_thread(
        &mut self,
        server: &mut AppServerSession,
        thread_id: ThreadId,
        name: String,
        origin: RenameOrigin,
    ) {
        let key = server.backend_id().thread(thread_id);
        if !self.backend_registry.observe(key.backend_id, thread_id) {
            return;
        }
        self.threads.rename_errors.remove(&key);
        self.cancel_thread_title_generation(thread_id);
        let tx = self.backend_completion_sender(key.backend_id);
        let shutdown = self.cloud_title_shutdown.subscribe();
        let frames = self.chat_widget.frame_requester();
        let confirmed = if self.chat_widget.thread_id() == Some(thread_id) {
            self.chat_widget.thread_name()
        } else {
            let overview = &self.threads.overview;
            overview
                .threads
                .get(&thread_id)
                .and_then(Option::as_ref)
                .or_else(|| overview.search_matches.get(&thread_id))
                .and_then(|thread| thread.name.clone())
        };
        let (source, edits) = self.threads.renames.entry(key).or_insert_with(|| {
            let previous = server.retire_automatic_name(thread_id);
            (origin, Edits::new(confirmed, frames, previous))
        });
        *source = origin;
        let mut writer = server.request_view();
        edits.set(
            name.clone(),
            |name| async move {
                let result = writer.thread_set_name(thread_id, name).await;
                result.map_err(|error| error.to_string())
            },
            move |saved| {
                tx.send(AppEvent::ThreadNameSaved { key, saved });
                drop(shutdown);
            },
        );
        self.chat_widget
            .display_thread_name(thread_id, name.clone());
        self.track_side_chat_title(thread_id, &name_update(thread_id, Some(name)));
        self.repaint_agents_overview();
    }

    pub(super) async fn finish_thread_rename(
        &mut self,
        server: &mut AppServerSession,
        key: ThreadKey,
        saved: Saved,
    ) {
        let Some((origin, edits)) = self.threads.renames.get_mut(&key) else {
            return;
        };
        let origin = *origin;
        let result = edits.finish(saved);
        let name = edits.confirmed().cloned();
        if self.backend_registry.owner(key.thread_id) != Some(key.backend_id) {
            self.threads.renames.remove(&key);
            return;
        }
        self.remember_name(key, name.clone()).await;
        let Some(result) = result else { return };
        self.threads.renames.remove(&key);
        if result.is_ok() && server.backend_id() == key.backend_id {
            server.side_chat_fork_names.remove(&key.thread_id);
        }
        let failure = result.err().map(|(draft, error)| {
            let target = match origin {
                RenameOrigin::Chat => "thread",
                RenameOrigin::Overview { .. } => "task",
            };
            (draft, format!("Failed to rename {target}: {error}"))
        });
        self.settle_rename(key, origin, name, failure);
        if self.chat_widget.thread_id() == Some(key.thread_id) {
            self.chat_widget.maybe_send_next_queued_input();
        }
    }

    // Pending writes change presentation only. Replay keeps the latest confirmed name.
    async fn remember_name(&mut self, key: ThreadKey, name: Option<String>) {
        let id = key.thread_id;
        let update = name_update(id, name.clone());
        let channel = self.threads.thread_event_channels.get(&id);
        self.saved_openings
            .observe(key.backend_id, id, channel, &update);
        let live = channel.map(|c| &c.store);
        let parked = self.threads.parked_stores.get(&key);
        if let Some(store) = live.or_else(|| parked.map(|p| &p.store)) {
            let mut store = store.lock().await;
            if let Some(session) = &mut store.session {
                session.thread_name = name;
            }
            store.push_notification_ref(&update);
        }
    }

    /// A retired connection cannot send receipts. Settle before installing fresh metadata.
    pub(super) fn interrupt_thread_renames(&mut self, owner: BackendId) {
        let renames = &mut self.threads.renames;
        let pending: Vec<_> = renames
            .extract_if(|key, _| key.backend_id == owner)
            .collect();
        for (key, (origin, edits)) in pending {
            let (name, draft) = edits.interrupt();
            let failure = draft.map(|title| {
                let error = format!("Connection lost before confirming the title “{title}”.");
                (title, error)
            });
            self.settle_rename(key, origin, name, failure);
        }
    }

    fn settle_rename(
        &mut self,
        key: ThreadKey,
        origin: RenameOrigin,
        name: Option<String>,
        failure: Option<(String, String)>,
    ) {
        let thread_id = key.thread_id;
        let update = name_update(thread_id, name.clone());
        if self.chat_widget.thread_id() == Some(thread_id) {
            self.chat_widget.display_thread_name(thread_id, name);
        } else if let Some(view) = self.thread_views.get_mut(key) {
            view.chat_widget.display_thread_name(thread_id, name);
        }
        let matches = &self.threads.overview.search_matches;
        if let Some((draft, _)) = &failure
            && let RenameOrigin::Overview { selection } = origin
            && self.overview_selected_thread_id() == selection
            && (selection.is_some() || matches.contains_key(&thread_id))
            && self.agents_overview_has_focus()
            && let Ok(mut state) = self.agents_overview.view_state.lock()
            && !state.editing_metadata()
            && state.input.text().is_empty()
        {
            state.set_rename_input(draft, &self.keymap);
            state.rename_target = Some(thread_id);
        }
        self.track_agents_overview_notification(&update);
        self.track_side_chat_title(thread_id, &update);
        let event = AppServerEvent::ServerNotification(Box::new(update));
        self.observe_cloud_row(key.backend_id, &event);
        self.repaint_agents_overview();
        if let Some((_, error)) = failure {
            match origin {
                RenameOrigin::Overview { .. } => self.add_agents_overview_error(error),
                RenameOrigin::Chat => {
                    self.threads.rename_errors.insert(key, error);
                    self.restore_thread_rename();
                }
            }
        }
    }
}
