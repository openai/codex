//! Maintain read-only Cloud subscriptions for the rows visible in Command Center.

use super::backend_sessions::BackendSessions;
use super::*;
use crate::backend_id::BackendId;
use crate::backend_id::ThreadKey;
use codex_app_server_client::CloudRequestHandle;

#[derive(Default)]
pub(super) struct CloudRows {
    owner: Option<BackendId>,
    sign_in_required: bool,
    wanted: Vec<ThreadKey>,
    handle: Option<CloudRequestHandle>,
    rows: HashMap<ThreadKey, Row>,
}

#[derive(Default)]
struct Row {
    preview: Option<Box<super::cloud_open::CloudOpen>>,
}

impl CloudRows {
    pub(super) fn manages(&self, owner: BackendId) -> bool {
        self.owner == Some(owner) && (self.handle.is_some() || self.sign_in_required)
    }

    fn check_access(&mut self, owner: BackendId) -> Result<(), &'static str> {
        if self.sign_in_required {
            return Err("Cloud sign-in changed. Sign in again and reopen Codex.");
        }
        let handle = self.handle.as_ref();
        if handle.is_some_and(CloudRequestHandle::model_catalog_is_current) {
            return Ok(());
        }
        self.reset();
        self.owner = Some(owner);
        Err("Cloud connection changed. Reopen Codex to continue.")
    }

    pub(super) fn contains(&self, key: ThreadKey) -> bool {
        self.wanted.contains(&key)
    }

    pub(super) fn preview(&mut self, key: ThreadKey) -> Option<&mut super::cloud_open::CloudOpen> {
        if !self.handle.as_ref()?.model_catalog_is_current() {
            self.clear_previews();
        }
        self.rows.get_mut(&key)?.preview.as_deref_mut()
    }

    pub(super) fn clear_previews(&mut self) {
        for row in self.rows.values_mut() {
            row.preview = None;
        }
    }

    pub(super) fn reset(&mut self) {
        if let Some(handle) = self.handle.take() {
            handle.set_visible_threads(Default::default());
        }
        *self = Self::default();
    }
}

impl App {
    pub(super) fn eligible_cloud_row(&self, key: ThreadKey) -> bool {
        let id = key.thread_id;
        let overview = &self.threads.overview;
        let view = self.thread_views.get(key);
        self.backend_registry.owner(id) == Some(key.backend_id)
            && self.check_thread_owner(key).is_ok()
            && !overview.pending_archives.contains_key(&id)
            && !overview.archived_threads.contains(&id)
            && view.is_none_or(|v| !v.chat_widget.is_archived_view())
            && !overview.removed_threads.contains(&id)
            && !overview.is_unused_startup(id)
            && !self.threads.side_threads.contains_key(&id)
    }

    pub(super) fn update_cloud_rows(&mut self, tui: &tui::Tui, backends: &BackendSessions) {
        let owner = self.backend_registry.connected_cloud_owner();
        let slot = owner.and_then(|id| backends.listening_slot(id));
        let server = slot.map(|slot| backends.session_at(slot));
        let rows = &mut self.agents_overview.cloud_rows;
        if rows.owner != server.map(AppServerSession::backend_id) {
            rows.reset();
        }
        let Some(server) = server else { return };
        let owner = server.backend_id();
        if rows.owner.is_none() {
            rows.owner = Some(owner);
            if let AppServerRequestHandle::Cloud(handle) = server.request_handle()
                && handle.set_visible_threads(Default::default())
            {
                rows.handle = Some(handle);
            }
        }
        let Some(handle) = rows.handle.clone() else {
            return;
        };
        let current = self.thread_views.current_key();
        let editing = current
            .filter(|k| k.backend_id == owner && self.chat_widget.cloud_connection_pending());
        let mut wanted = self.agents_overview.view().rendered_threads.clone();
        if let Some(key) = editing {
            wanted.retain(|k| *k != key);
            wanted.insert(0, key);
        }
        wanted.retain(|k| k.backend_id == owner && self.eligible_cloud_row(*k));
        let rows = &mut self.agents_overview.cloud_rows;
        if wanted != rows.wanted || (!wanted.is_empty() && !handle.model_catalog_is_current()) {
            let denied = rows.check_access(owner).is_err();
            if editing.is_some_and(|k| denied || (rows.contains(k) && !wanted.contains(&k))) {
                let editor = &mut self.thread_views.current_mut().chat_widget;
                editor.fail_cloud_connection();
            }
            if denied {
                return;
            }
            handle
                .set_visible_threads(wanted.iter().map(|key| key.thread_id.to_string()).collect());
            rows.rows.retain(|key, _| wanted.contains(key));
            for key in rows.wanted.iter().filter(|key| !wanted.contains(key)) {
                if self.thread_views.get(*key).is_some_and(|v| {
                    v.chat_widget.cloud_connection_pending()
                        && !v.chat_widget.has_unsent_input()
                        && v.event_store().is_none()
                }) {
                    self.thread_views.remove(*key);
                }
            }
            rows.wanted.clone_from(&wanted);
            tui.frame_requester().schedule_frame();
        }
    }
}
