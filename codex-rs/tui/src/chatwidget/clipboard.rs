//! Handle clipboard feedback and image paste after the app checks worker availability.
//! Pending feedback belongs to this widget, so switching conversations discards it.

use super::*;
use crate::clipboard_copy::worker::CopyResult;
use crate::clipboard_paste::PasteImageError;

const IMAGE_PASTE_REPEAT_WINDOW: Duration = Duration::from_millis(/*millis*/ 250);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClipboardPasteContext {
    Composer,
    DraftHandoff,
}

/// Per-modal clipboard results prevent a late completion from updating a new view.
pub(crate) type CopyNotice = Option<(Instant, Line<'static>)>;
pub(crate) type StatusCopyFeedback = tokio::sync::watch::Sender<CopyNotice>;

pub(super) enum PendingCopy {
    Message(u64, String, Option<StatusCopyFeedback>),
    Selection(u64),
}

impl ChatWidget {
    /// Recognize image paste shortcuts, including presses consumed by repeat suppression.
    pub(super) fn image_paste_key_action(
        &mut self,
        key: KeyEvent,
        context: ClipboardPasteContext,
    ) -> Option<KeyEventAction> {
        let shift_insert = cfg!(windows) && key_hint::shift(KeyCode::Insert).is_press(key);
        let image_paste = key.kind == KeyEventKind::Press
            && ((matches!(key.code, KeyCode::Char(c) if c.eq_ignore_ascii_case(&'v'))
                && key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT))
                || shift_insert);
        if !image_paste {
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
        let text_fallback = (shift_insert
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
        let result = crate::clipboard_paste::paste_image_as_png();
        #[cfg(target_os = "linux")]
        let result = result.or_else(crate::clipboard_paste::try_wsl_clipboard_fallback);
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
        let (png, info) = result?;
        tracing::debug!(
            "pasted image size={}x{} format={}",
            info.width,
            info.height,
            info.encoded_format.label()
        );
        self.attach_clipboard_image(&png, context)
    }

    pub(crate) fn show_paste_pending(&mut self) {
        self.bottom_pane.show_footer_flash(
            "Paste pending. Review the draft before sending."
                .dim()
                .into(),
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
