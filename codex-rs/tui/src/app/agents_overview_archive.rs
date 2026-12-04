//! Reconcile archived history with live lifecycle events and restore the selected match.
use super::App;
use super::agents_overview_discovery::is_overview_root;
use super::agents_overview_discovery::matches_query;
use crate::app_server_session::AppServerSession;
use crate::app_server_session::ThreadParamsMode;
use codex_app_server_client::AppServerRequestHandle;
use codex_app_server_protocol::ThreadStatus;
use codex_protocol::ThreadId;
use std::sync::PoisonError;
use uuid::Uuid;

impl App {
    pub(super) fn archive_agents_overview_thread(&mut self, id: ThreadId) {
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
                && owner == self.app_server_backend_id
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

    pub(super) async fn restore_archived_agents_overview_thread(
        &mut self,
        tui: &mut crate::tui::Tui,
        app_server: &mut AppServerSession,
        thread_id: ThreadId,
        scan_id: Uuid,
    ) -> bool {
        let overview = &self.agents_overview;
        let pending = overview
            .view_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .history
            .as_mut()
            .filter(|search| search.scan_id == scan_id && search.id == overview.search_id)
            .and_then(|search| search.restore_pending.take_if(|id| *id == thread_id));
        if pending.is_none()
            || !self
                .threads
                .overview
                .search_matches
                .contains_key(&thread_id)
            || !self.threads.overview.archived_threads.contains(&thread_id)
            || self
                .threads
                .overview
                .pending_archives
                .contains_key(&thread_id)
            || self.backend_registry.owner(thread_id) != Some(app_server.backend_id())
            || app_server.thread_params_mode() == ThreadParamsMode::Cloud
            || self.windows_sandbox_blocks_thread_switch()
            || ((self.current_displayed_thread_id() != Some(thread_id)
                || (self.thread_unavailable(thread_id) && !self.chat_widget.is_read_only_view()))
                && self.reject_pending_permission_root_switch())
        {
            return false;
        }
        let state = self.agents_overview.view_state.clone();
        state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .restoring = true;
        let events = tui.event_stream();
        let result = super::agents_overview_actions::run_lifecycle_modal(
            tui,
            self,
            app_server.thread_unarchive(thread_id),
            events,
        )
        .await;
        state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .restoring = false;
        let mut thread = match result.and_then(|result| result) {
            Ok(thread) => thread,
            Err(error) => {
                self.show_agents_overview_error(
                    Some("Unable to restore archived task"),
                    error.to_string(),
                );
                return false;
            }
        };
        thread.turns.clear();
        self.unarchive_agents_overview_thread(thread_id);
        self.threads
            .overview
            .threads
            .insert(thread_id, Some(thread));
        self.agents_overview.selection_after_removal = Some(thread_id);
        self.repaint_agents_overview();
        true
    }
}
