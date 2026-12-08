//! Resolve a thread's presentation from the backend's response to an open attempt.
//! Only recognized attachment restrictions allow replaying history without a live composer.

use super::*;
use crate::chatwidget::ReadOnlyThread;
use crate::local_settings::LocalSettings;
use codex_app_server_protocol::ModelProviderError;

#[derive(Debug, thiserror::Error)]
#[error("Failed to load chat history: {0}")]
pub(super) struct HistoryReadError(color_eyre::Report);

enum Restriction {
    ReadOnly(ReadOnlyThread),
    Provider(ModelProviderError),
}

#[derive(Default)]
pub(super) struct ThreadOpenState {
    restriction: Option<Restriction>,
    history_notice: Option<&'static str>,
}

impl ThreadOpenState {
    pub(super) fn read_only(reason: ReadOnlyThread) -> Self {
        Self {
            restriction: Some(Restriction::ReadOnly(reason)),
            history_notice: None,
        }
    }

    pub(super) fn is_interactive(&self) -> bool {
        self.restriction.is_none()
    }

    pub(super) fn from_error(error: &color_eyre::Report, thread_id: ThreadId) -> Option<Self> {
        if let Some(error) = crate::app_server_session::model_provider_error(error) {
            Some(Self {
                restriction: Some(Restriction::Provider(error)),
                history_notice: None,
            })
        } else {
            archived_thread::read_only_reason(error, thread_id).map(Self::read_only)
        }
    }

    pub(super) async fn read_history(
        &mut self,
        server: &mut AppServerSession,
        config: &Config,
        local_settings: &LocalSettings,
        thread_id: ThreadId,
    ) -> Result<AppServerStartedThread> {
        let (thread, notice) = server
            .read_thread_for_viewing(config, local_settings, thread_id)
            .await
            .map_err(HistoryReadError)?;
        self.history_notice = notice;
        Ok(thread)
    }

    /// Block startup input before the first history replay.
    pub(super) fn prepare_widget(&self, widget: &mut ChatWidget) {
        match &self.restriction {
            Some(Restriction::Provider(error)) => {
                widget.show_provider_error(error.clone(), /*rejected_message_id*/ None)
            }
            Some(Restriction::ReadOnly(reason)) => widget.show_read_only_thread(*reason),
            None => {}
        }
    }

    pub(super) fn apply(&self, app: &mut App, thread_id: ThreadId) {
        if let Some(Restriction::ReadOnly(reason)) = self.restriction {
            archived_thread::show_read_only_thread(app, thread_id, reason);
        } else {
            self.prepare_widget(&mut app.chat_widget);
        }
        if let Some(notice) = self.history_notice {
            app.chat_widget
                .add_info_message(notice.to_string(), /*hint*/ None);
        }
    }
}
