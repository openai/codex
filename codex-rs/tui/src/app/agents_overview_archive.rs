//! Reconcile archived history with live lifecycle events.
use super::App;
use super::agents_overview_discovery::is_overview_root;
use super::agents_overview_discovery::matches_query;
use codex_app_server_client::AppServerRequestHandle;
use codex_app_server_protocol::ThreadStatus;
use codex_protocol::ThreadId;
use std::sync::PoisonError;

impl App {
    pub(super) fn archive_agents_overview_thread(&mut self, id: ThreadId) {
        for archive in self.threads.overview.pending_archives.values_mut() {
            archive.restored.remove(&id);
        }
        let overview = &self.agents_overview;
        // A duplicate archive must not undo a subsequent deletion or move selection twice.
        if self.threads.overview.removed_threads.contains(&id) {
            return;
        }
        let saved = {
            let owner = self.backend_registry.owner(id);
            let state = overview
                .view_state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let active_search = state
                .history
                .as_ref()
                .is_some_and(|search| search.id == overview.search_id)
                && owner == Some(self.selected_backend_id())
                && owner
                    .and_then(|owner| self.backend_registry.request_handle(owner))
                    .is_some_and(|handle| !matches!(handle, AppServerRequestHandle::Cloud(_)));
            self.threads
                .overview
                .threads
                .get(&id)
                .and_then(Option::as_ref)
                .or_else(|| self.threads.overview.search_matches.get(&id))
                .filter(|thread| {
                    active_search
                        && is_overview_root(thread)
                        && matches_query(thread, &state.search.to_lowercase())
                })
                .cloned()
        };
        let unread = self.threads.overview.unread.contains(&id);
        self.remove_agents_overview_thread(id);
        let overview = &mut self.agents_overview;
        self.threads.overview.archived_threads.insert(id);
        if let Some(search) = &mut overview
            .view_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .history
        {
            search.archive_changes.insert(id);
            // Active and archived indices are different projections of the saved order.
            search.cursor.refresh_pins |= saved.is_some();
        }
        if let Some(mut thread) = saved {
            thread.status = ThreadStatus::NotLoaded;
            self.threads.overview.search_matches.insert(id, thread);
            if unread {
                self.threads.overview.unread.insert(id);
            }
        }
    }

    pub(super) fn unarchive_agents_overview_thread(&mut self, id: ThreadId) {
        let owner = self.backend_registry.owner(id);
        // A restored runtime cannot own a request from before its archive.
        let overview = &mut self.threads.overview;
        let source = id.to_string();
        self.threads
            .dynamic_tool_tasks
            .retain(|(backend, _), task| {
                task.source != source
                    || task.deferred.is_none()
                    || (owner != Some(*backend)
                        && !overview.archive_blocks_work(backend.thread(id)))
            });
        for (key, archive) in &mut overview.pending_archives {
            if owner == Some(key.backend_id) || archive.protects(&id) {
                archive.restored.insert(id);
            }
        }
        let overview = &mut self.agents_overview;
        self.threads.overview.removed_threads.remove(&id);
        self.threads.overview.archived_threads.remove(&id);
        if let Some(thread) = self.threads.overview.search_matches.remove(&id) {
            self.threads.overview.threads.insert(id, Some(thread));
        }
        self.threads.overview.archived_pins.retain(|pin| *pin != id);
        overview.pin_refresh_requested = true;
        if let Some(search) = &mut overview
            .view_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .history
        {
            search.archive_changes.insert(id);
            self.threads.overview.refresh_thread_ids.insert(id);
        }
    }
}
