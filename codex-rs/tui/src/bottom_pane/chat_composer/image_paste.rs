//! Reserve an image's original insertion point without blocking subsequent draft edits.
//! The hint and submit guard follow the reservation until delivery or cancellation.

use super::*;

impl ChatComposer {
    pub(crate) fn reserve_image_paste(&mut self, cancel: tokio_util::sync::CancellationToken) {
        self.draft.textarea.reserve_image_paste(cancel);
        self.footer.image_submit_blocked = false;
    }

    pub(crate) fn image_paste_is_current(&self) -> bool {
        self.history_search.is_none()
            && self.draft.textarea.vim_query().is_none()
            && self.draft.textarea.pending_image_target().is_some()
    }

    pub(super) fn guard_pending_image(&mut self) -> bool {
        self.footer.image_submit_blocked = self.draft.textarea.pending_image_target().is_some();
        self.footer.image_submit_blocked
    }

    pub(crate) fn finish_image_paste(&mut self, path: tempfile::TempPath) {
        self.flush_pending_paste_burst();
        let Some(target) = self.draft.textarea.pending_image_target() else {
            return;
        };
        let path = self
            .app_event_tx
            .pasted_images
            .register(path, std::path::Path::new("image.png"));
        self.attach_image_at(path, target);
        self.sync_popups();
    }
}
