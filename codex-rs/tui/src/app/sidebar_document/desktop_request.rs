//! A tab owns one cancellable desktop handoff. The worker keeps its permit
//! until the system call returns, even when the tab times out or closes.

use crate::app_server_session::AppServerSession;
use crate::sidebar_file::Action;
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

type Outcome = Result<(), &'static str>;

#[derive(Default)]
pub(in crate::app) enum DesktopRequest {
    #[default]
    Idle,
    Pending {
        deadline: Instant,
        result: oneshot::Receiver<Outcome>,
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
        file: LocalFile,
        action: Action,
    ) -> Self {
        let deadline = Instant::now() + Duration::from_secs(10);
        let (mut tx, result) = oneshot::channel();
        let worker = tui.desktop_worker.clone();
        let frames = tui.frame_requester();
        let fs = server.file_system();
        tokio::spawn(async move {
            let resolved = tokio::select! {
                biased;
                _ = tx.closed() => return,
                result = fs.verified_file(thread, &original, &path, Some(file)) => result,
            };
            if resolved != Some(file) {
                let _ = tx.send(Err("File changed. Reopen preview."));
                frames.schedule_frame();
                return;
            }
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
                let result = file.perform(action, &path, || {
                    tx.is_closed() || Instant::now() >= deadline
                });
                if tx.send(result).is_ok() {
                    frames.schedule_frame();
                }
            });
        });
        Self::Pending { deadline, result }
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
                // The Linux portal acknowledges submission, not the user's selection.
                #[cfg(target_os = "linux")]
                Ok(Ok(())) => {
                    *self = Self::Idle;
                    return;
                }
                Ok(result) => result,
            },
        };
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
