//! Preloads the highlighted Cloud task's recent transcript for immediate read-only display.
//! The bounded reactive cache belongs to the overview and is invalidated with its discovery scope.

use super::App;
use crate::backend_id::ThreadKey;
use crate::reactive::Resource;
use crate::reactive::Resources;
use crate::resume_picker::SessionTarget;
use crate::tui::FrameRequester;
use codex_app_server_client::AppServerRequestHandle;
use codex_app_server_protocol::ThreadItem;
use std::time::Duration;

#[derive(Eq, PartialEq)]
pub(super) struct PreviewKey {
    thread: ThreadKey,
    updated_at: i64,
    recency_at: Option<i64>,
}

pub(super) type CloudPreviews = Resources<PreviewKey, Vec<ThreadItem>>;

impl App {
    pub(super) fn preload_cloud_overview_thread(&mut self, frames: FrameRequester) {
        let Some(thread_id) = self.overview_selected_thread_id() else {
            return;
        };
        let key = self.thread_view_key(thread_id);
        let rows = &self.agents_overview.cloud_rows;
        let preview = self.local_settings.transcript_mode.is_owned() && rows.needs_preview(key);
        if rows.manages(key.backend_id) && !preview {
            return;
        }
        self.bind_cloud_preview(thread_id, frames);
    }

    pub(super) fn bind_cloud_preview(
        &mut self,
        thread_id: codex_protocol::ThreadId,
        frames: FrameRequester,
    ) {
        let Some(owner) = self.backend_registry.owner(thread_id) else {
            return;
        };
        let Some(AppServerRequestHandle::Cloud(handle)) =
            self.backend_registry.request_handle(owner)
        else {
            return;
        };
        if !handle.model_catalog_is_current() {
            self.agents_overview.cloud_previews.clear();
            return;
        }
        let Some(thread) = self
            .threads
            .overview
            .threads
            .get(&thread_id)
            .and_then(Option::as_ref)
            .or_else(|| self.threads.overview.search_matches.get(&thread_id))
        else {
            return;
        };
        let key = PreviewKey {
            thread: owner.thread(thread_id),
            updated_at: thread.updated_at,
            recency_at: thread.recency_at,
        };
        self.agents_overview
            .cloud_previews
            .bind(key, frames, async move {
                tokio::time::timeout(
                    Duration::from_secs(15),
                    handle.read_native_thread_preview(&thread_id.to_string()),
                )
                .await
                .map_err(|_| "Cloud preview timed out".to_owned())?
                .ok_or_else(|| "Cloud preview unavailable".to_owned())?
                .map_err(|error| error.to_string())
            });
    }

    pub(super) fn cloud_open_preview(
        &self,
        target: &SessionTarget,
        frames: FrameRequester,
    ) -> Option<Resource<Vec<ThreadItem>>> {
        let AppServerRequestHandle::Cloud(handle) =
            self.backend_registry.request_handle(target.backend_id)?
        else {
            return None;
        };
        if !handle.model_catalog_is_current() {
            return None;
        }
        let (key, resource) = self.agents_overview.cloud_previews.selected()?;
        if key.thread != target.backend_id.thread(target.thread_id) {
            return None;
        }
        let listed = self.threads.overview.listed(target.thread_id);
        if listed.is_some_and(|t| (t.updated_at, t.recency_at) != (key.updated_at, key.recency_at))
        {
            return None;
        }
        Some(resource.clone().guarded(frames, move || {
            let handle = handle.clone();
            async move { handle.preview_login_is_current().await }
        }))
    }
}

#[cfg(test)]
#[path = "agents_overview_preload_tests.rs"]
mod tests;
