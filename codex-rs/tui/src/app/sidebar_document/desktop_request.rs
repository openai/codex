//! A tab or transcript click owns a cancellable desktop handoff. The worker keeps its permit
//! until the system call returns, even when the tab times out or closes.

use crate::app_server_session::AppServerSession;
use crate::sidebar_file::Action;
use crate::sidebar_file::ChooserAck;
use crate::sidebar_file::LocalFile;
use crate::tui::FrameRequester;
use crate::tui::Tui;
use codex_app_server_client::AppServerPath;
use codex_protocol::ThreadId;
use codex_utils_path_uri::PathUri;
use std::time::Duration;
use std::time::Instant;
use tokio::sync::oneshot;
use tokio::sync::oneshot::error::TryRecvError;

type Outcome<T = ()> = Result<T, &'static str>;

pub(super) struct DesktopPreview {
    pub(super) file: LocalFile,
    #[cfg(target_os = "macos")]
    pub(super) selected_entry: Option<String>,
}

#[derive(Default)]
pub(in crate::app) enum DesktopRequest {
    #[default]
    Idle,
    Pending {
        deadline: Instant,
        result: oneshot::Receiver<Outcome<Option<ChooserAck>>>,
    },
    Finished {
        outcome: Outcome,
        expires_at: Instant,
    },
}

impl DesktopRequest {
    pub(super) fn start(
        tui: &Tui,
        server: &AppServerSession,
        thread: ThreadId,
        original: AppServerPath,
        path: PathUri,
        desktop_preview: Option<DesktopPreview>,
        action: Action,
    ) -> Self {
        let preview = desktop_preview.as_ref().map(|p| p.file);
        #[cfg(target_os = "macos")]
        let selected_entry = desktop_preview.and_then(|p| p.selected_entry);
        let folder = preview.is_some_and(LocalFile::is_folder);
        let deadline = Instant::now() + Duration::from_secs(10);
        // The desktop may ask the user to pick an app even for a default open.
        #[cfg(target_os = "linux")]
        let deadline = if folder || matches!(action, Action::OpenDefault | Action::OpenBrowser) {
            deadline + crate::sidebar_file::CHOOSER_TIMEOUT
        } else {
            deadline
        };
        let (mut tx, result) = oneshot::channel();
        let worker = tui.desktop_worker.clone();
        let frames = tui.frame_requester();
        let fs = server.file_system();
        tokio::spawn(async move {
            let verify = async {
                if let Some(file) = preview
                    && !folder
                {
                    return fs
                        .verified_file(thread, &original, &path, preview)
                        .await
                        .filter(|current| *current == file);
                }
                let resolved = fs.resolve_thread_file(thread, &original).await.ok()?;
                if !crate::app_server_session::fs::same_document_path(&resolved, &path) {
                    return None;
                }
                // Folder identity is checked against the listing on the desktop worker.
                if let Some(folder) = preview {
                    return (action == Action::Reveal).then_some(folder);
                }
                LocalFile::inspect_transcript(&path, action).await
            };
            let resolved = tokio::select! {
                biased;
                _ = tx.closed() => return,
                result = verify => result,
            };
            let Some(file) = resolved else {
                let _ = tx.send(Err(if folder {
                    "Folder changed. Reopen the link."
                } else {
                    "File changed. Reopen preview."
                }));
                frames.schedule_frame();
                return;
            };
            let Ok(permit) = worker.try_acquire_owned() else {
                let _ = tx.send(Err("Desktop busy. Try again."));
                frames.schedule_frame();
                return;
            };
            #[cfg(target_os = "linux")]
            {
                let result = tokio::select! {
                    biased;
                    _ = tx.closed() => return,
                    result = tokio::time::timeout_at(deadline.into(), crate::sidebar_file::perform(file, action, &path, permit)) =>
                        result.unwrap_or(Err("Desktop portal timed out")),
                };
                if tx.send(result).is_ok() {
                    frames.schedule_frame();
                }
            }
            #[cfg(not(target_os = "linux"))]
            // A stalled desktop service must not block runtime shutdown.
            let _ = std::thread::Builder::new().spawn(move || {
                let _permit = permit;
                let result = file.perform(
                    action,
                    &path,
                    #[cfg(target_os = "macos")]
                    selected_entry.as_deref(),
                    || tx.is_closed() || Instant::now() >= deadline,
                );
                if tx.send(result.map(|()| None)).is_ok() {
                    frames.schedule_frame();
                }
            });
        });
        Self::Pending { deadline, result }
    }

    pub(super) async fn succeeded(self) -> bool {
        let Self::Pending { deadline, result } = self else {
            return false;
        };
        matches!(
            tokio::time::timeout_at(deadline.into(), result).await,
            Ok(Ok(Ok(None)))
        )
    }

    pub(in crate::app) fn is_pending(&self) -> bool {
        matches!(self, Self::Pending { .. })
    }

    pub(in crate::app) fn cancel(&mut self) -> bool {
        if !self.is_pending() {
            return false;
        }
        *self = Self::Idle;
        true
    }

    /// Advance independently of whether any footer rows fit.
    pub(super) fn advance(&mut self, now: Instant, frames: &FrameRequester) {
        let outcome = match self {
            Self::Idle => return,
            Self::Finished { expires_at, .. } => {
                if *expires_at <= now {
                    *self = Self::Idle;
                } else {
                    frames.schedule_frame_in(*expires_at - now);
                }
                return;
            }
            Self::Pending { deadline, result } => match result.try_recv() {
                Err(TryRecvError::Empty) if now < *deadline => {
                    frames.schedule_frame_in(*deadline - now);
                    return;
                }
                Err(TryRecvError::Empty) => Err("Open timed out"),
                Err(TryRecvError::Closed) => Err("Could not open file"),
                Ok(Ok(Some(ack))) => {
                    let outcome = *ack.status.get_or_init(|| Ok(()));
                    if outcome.is_ok() {
                        let _ = ack.accepted.send(());
                    }
                    outcome
                }
                Ok(result) => result.map(|_| ()),
            },
        };
        if cfg!(target_os = "linux") && outcome.is_ok() {
            *self = Self::Idle;
            return;
        }
        let duration = Duration::from_secs(4);
        *self = Self::Finished {
            outcome,
            expires_at: now + duration,
        };
        frames.schedule_frame_in(duration);
    }

    pub(super) fn error(&self) -> Option<&'static str> {
        match self {
            Self::Finished {
                outcome: Err(message),
                ..
            } => Some(message),
            _ => None,
        }
    }
}
