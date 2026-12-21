//! Handle clipboard feedback and image paste after the app checks worker availability.
//! Pending feedback belongs to this widget, so switching conversations discards it.

use super::*;
use crate::clipboard_copy::worker::CopyResult;
use crate::clipboard_paste::PasteImageError;
use crate::clipboard_paste::image_job::ImageJob;
use crate::tui::TuiEvent;

const IMAGE_PASTE_REPEAT_WINDOW: Duration = Duration::from_millis(/*millis*/ 250);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClipboardPasteContext {
    Composer,
    /// An empty bracketed paste may have no image, so clipboard misses stay silent.
    EmptyPaste,
    DraftHandoff,
}

/// Per-modal clipboard results prevent a late completion from updating a new view.
pub(crate) type CopyNotice = Option<(Instant, Line<'static>)>;
pub(crate) type StatusCopyFeedback = tokio::sync::watch::Sender<CopyNotice>;

pub(super) enum PendingCopy {
    Message(u64, String, Option<StatusCopyFeedback>),
    Selection(u64),
}

pub(super) struct PendingImagePaste {
    job: ImageJob,
    thread: Option<ThreadId>,
    context: ClipboardPasteContext,
}

impl ChatWidget {
    pub(crate) fn cancel_image_paste(&mut self) {
        if self.pending_image_paste.take().is_some() {
            self.request_redraw();
        }
    }

    pub(crate) fn start_image_paste(
        &mut self,
        context: ClipboardPasteContext,
        read: impl FnOnce(FrameRequester) -> Result<ImageJob, PasteImageError>,
    ) {
        if self.pending_image_paste.is_some()
            || self.has_active_view()
            || !self.can_attach_clipboard_image(context)
        {
            return;
        }
        match read(self.frame_requester.clone()) {
            Ok(job) => {
                if context == ClipboardPasteContext::DraftHandoff {
                    self.bottom_pane.settle_before_handoff_image();
                }
                let implicit = context == ClipboardPasteContext::EmptyPaste;
                self.bottom_pane
                    .reserve_image_paste(job.cancel.clone(), implicit);
                self.pending_image_paste = Some(PendingImagePaste {
                    job,
                    thread: self.thread_id,
                    context,
                });
                self.request_redraw();
            }
            Err(_) if context == ClipboardPasteContext::EmptyPaste => {}
            Err(error) => self.add_error_message(format!("Failed to paste image: {error}")),
        }
    }

    pub(crate) fn finish_image_paste(&mut self, event: &TuiEvent, visible: bool) {
        let Some(pending) = self.pending_image_paste.as_mut() else {
            return;
        };
        if !visible
            || matches!(event, TuiEvent::FocusLost | TuiEvent::Resume)
            || pending.thread != self.thread_id
            || !self.bottom_pane.image_paste_is_current()
        {
            self.cancel_image_paste();
            return;
        }
        if !matches!(event, TuiEvent::Draw) {
            return;
        }
        let Some(result) = pending.job.poll(&self.frame_requester) else {
            return;
        };
        let context = pending.context;
        match result {
            Ok(paths) => {
                if self.can_attach_clipboard_image(context) {
                    self.bottom_pane.finish_image_paste(paths);
                    self.refresh_startup_recovery();
                }
            }
            Err(_) if context == ClipboardPasteContext::EmptyPaste => {}
            Err(error) => self.add_error_message(format!("Failed to paste image: {error}")),
        }
        self.cancel_image_paste();
    }

    pub(crate) fn handoff_image_deadline(&self) -> Option<Instant> {
        self.pending_image_paste
            .as_ref()
            .filter(|paste| paste.context == ClipboardPasteContext::DraftHandoff)
            .map(|paste| paste.job.deadline)
    }

    pub(crate) fn is_image_paste_key(&self, key: KeyEvent) -> bool {
        let shift_insert = cfg!(windows) && key_hint::shift(KeyCode::Insert).is_press(key);
        key.kind == KeyEventKind::Press
            && ((matches!(key.code, KeyCode::Char(c) if c.eq_ignore_ascii_case(&'v'))
                && key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                && self
                    .bottom_pane
                    .keymap()
                    .allows_image_paste(key, self.keymap_contexts()))
                || shift_insert)
    }

    /// Recognize image paste shortcuts, including presses consumed by repeat suppression.
    pub(super) fn image_paste_key_action(
        &mut self,
        key: KeyEvent,
        context: ClipboardPasteContext,
    ) -> Option<KeyEventAction> {
        if !self.is_image_paste_key(key) {
            if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Release) {
                self.suppress_image_paste_until = Instant::now();
            }
            return None;
        }
        let now = Instant::now();
        let suppressed = now < self.suppress_image_paste_until;
        self.suppress_image_paste_until = now + IMAGE_PASTE_REPEAT_WINDOW;
        if suppressed {
            return Some(KeyEventAction::None);
        }
        let local_linux = cfg!(target_os = "linux")
            && !crate::terminal_capabilities::is_ssh_session()
            && !crate::terminal_capabilities::is_wsl_session();
        let text_fallback = (key.code == KeyCode::Insert
            || (key.modifiers == KeyModifiers::CONTROL && (cfg!(windows) || local_linux)))
            .then_some(key.code);
        if text_fallback.is_some() && context == ClipboardPasteContext::Composer {
            self.bottom_pane.prepare_composer_clipboard_paste();
        }
        Some(KeyEventAction::PasteImage {
            text_fallback,
            context,
        })
    }

    pub(crate) fn paste_image(
        &mut self,
        context: ClipboardPasteContext,
        text_fallback: Option<KeyCode>,
    ) -> Result<(), PasteImageError> {
        let result = crate::clipboard_paste::read_clipboard_images(|| true)
            .and_then(|images| self.attach_clipboard_images(images, context));
        self.suppress_image_paste_until = Instant::now() + IMAGE_PASTE_REPEAT_WINDOW;
        if context == ClipboardPasteContext::DraftHandoff
            && text_fallback.is_some()
            && result
                .as_ref()
                .is_err_and(PasteImageError::allows_text_fallback)
        {
            // Settle typing before capturing the asynchronous text target.
            self.bottom_pane.prepare_composer_clipboard_paste();
        }
        result
    }

    pub(crate) fn show_paste_pending(&mut self) {
        self.bottom_pane.show_footer_flash(
            crate::bottom_pane::PASTE_REVIEW_HINT.dim().into(),
            Duration::from_secs(/*secs*/ 3),
        );
    }

    pub(super) fn show_clipboard_flash(&mut self, result: &CopyResult) {
        let line = match result {
            Ok(status) => Line::from(status.message("selection").dim()),
            Err(error) => Line::from(format!("Copy failed: {error}").red()),
        };
        self.bottom_pane
            .show_footer_flash(line, Duration::from_secs(/*secs*/ 3));
    }

    pub(crate) fn report_copy_result(
        &mut self,
        label: &str,
        result: &CopyResult,
        feedback: Option<StatusCopyFeedback>,
    ) {
        if let Ok(crate::clipboard_copy::CopyStatus::Pending(id)) = result {
            self.pending_clipboard =
                Some(PendingCopy::Message(*id, label.into(), feedback.clone()));
        }
        let message = match result {
            // A status report exists only in the panel, so /export cannot recover its fields.
            Ok(crate::clipboard_copy::CopyStatus::Unconfirmed) if feedback.is_some() => {
                format!("Sent {label} · try pasting")
            }
            Ok(status) => status.message(label),
            Err(error) => format!("Copy failed: {error}"),
        };
        if let Some(feedback) = feedback {
            let line = if result.is_err() {
                message.red()
            } else {
                message.dim()
            };
            let duration = Duration::from_secs(/*secs*/ 3);
            let _ = feedback.send(Some((Instant::now() + duration, line.into())));
        } else if result.is_err() {
            self.add_error_message(message);
        } else {
            self.add_info_message(message, /*hint*/ None);
        }
        self.request_redraw();
    }

    pub(crate) fn finish_clipboard(
        &mut self,
        completion: &(u64, CopyResult),
        composer_visible: bool,
    ) -> Option<usize> {
        let pending_id = match &self.pending_clipboard {
            Some(PendingCopy::Message(id, ..) | PendingCopy::Selection(id)) => Some(*id),
            None => None,
        };
        if pending_id == Some(completion.0) {
            match self.pending_clipboard.take() {
                Some(PendingCopy::Message(_, label, feedback)) => {
                    self.report_copy_result(&label, &completion.1, feedback);
                }
                Some(PendingCopy::Selection(_)) => self.show_clipboard_flash(&completion.1),
                None => {}
            }
        }
        self.bottom_pane
            .finish_composer_copy(completion, composer_visible)
    }
}

#[cfg(test)]
#[path = "clipboard_tests.rs"]
mod tests;
