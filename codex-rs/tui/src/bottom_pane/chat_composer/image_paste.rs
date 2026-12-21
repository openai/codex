//! Reserve a paste's original insertion point without blocking subsequent draft edits.
//! The hint and submit guard follow the reservation until delivery or cancellation.

use super::*;
use tokio_util::sync::CancellationToken;

impl ChatComposer {
    pub(in crate::bottom_pane) fn accepts_image_paste(&self) -> bool {
        self.input_enabled() && self.image_paste_enabled() && !self.is_bang_shell_command()
    }

    pub(crate) fn reserve_image_paste(&mut self, cancel: CancellationToken, implicit: bool) {
        self.draft.implicit_image_paste = implicit.then(|| cancel.clone());
        self.draft.textarea.reserve_image_paste(cancel);
        self.footer.image_submit_blocked = false;
    }

    // Only an explicit image paste can take precedence over a leading shell command.
    pub(super) fn prepare_shell_prefix(&mut self) -> bool {
        if let Some(cancel) = self.draft.implicit_image_paste.take() {
            cancel.cancel();
        }
        self.draft
            .textarea
            .pending_image_target()
            .is_none_or(|target| target.start() != 0)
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

    pub(crate) fn finish_image_paste(&mut self, files: Vec<tempfile::TempPath>) {
        self.flush_pending_paste_burst();
        let Some(target) = self.draft.textarea.pending_image_target() else {
            return;
        };
        let paths = self.app_event_tx.pasted_images.register_clipboard(files);
        self.attach_images_at(paths, target);
        self.sync_popups();
    }
}
