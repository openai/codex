//! One session-owned image reader survives chat switches, so an uninterruptible
//! native read cannot start a backlog. The draft owns cancellation and the files
//! to unlink, including while the worker still has one open for writing.

use super::PasteImageError;
#[cfg(target_os = "linux")]
use super::PastedImages;
use crate::tui::FrameRequester;
use std::sync::mpsc;
use std::time::Duration;
use std::time::Instant;
use tempfile::TempPath;
use tokio_util::sync::CancellationToken;

const TIMEOUT: Duration = Duration::from_secs(/*secs*/ 5);

pub(crate) struct ImageJob {
    pub(crate) cancel: CancellationToken,
    pub(crate) deadline: Instant,
    _cancel: tokio_util::sync::DropGuard,
    response: mpsc::Receiver<Progress>,
    files: Vec<TempPath>,
}

pub(crate) enum Progress {
    Writing(TempPath),
    Done(Result<(), PasteImageError>),
}

impl Progress {
    pub(crate) fn done(result: Result<(), PasteImageError>, deadline: Instant) -> Self {
        // The file iterator can stop at the deadline with only part of the batch staged.
        match result {
            Ok(()) if Instant::now() >= deadline => Self::Done(Err(PasteImageError::TimedOut)),
            result => Self::Done(result),
        }
    }
}

#[derive(Default)]
pub(crate) struct ImageWorker {
    active: Option<(CancellationToken, mpsc::Receiver<()>)>,
}

impl ImageWorker {
    pub(crate) fn is_reading(&self) -> bool {
        self.active.as_ref().is_some_and(|(cancel, done)| {
            !cancel.is_cancelled() && matches!(done.try_recv(), Err(mpsc::TryRecvError::Empty))
        })
    }

    pub(crate) fn start(&mut self, frames: FrameRequester) -> Result<ImageJob, PasteImageError> {
        if let Some((_, done)) = &self.active
            && matches!(done.try_recv(), Err(mpsc::TryRecvError::Empty))
        {
            return Err(PasteImageError::ClipboardUnavailable(
                "image read is still busy".into(),
            ));
        }
        let deadline = Instant::now() + TIMEOUT;
        let (job, sender) = ImageJob::new(deadline);
        let cancel = job.cancel.clone();
        let (running, done) = mpsc::channel();
        self.active = Some((cancel.clone(), done));
        frames.schedule_frame_in(TIMEOUT);
        std::thread::Builder::new()
            .name("clipboard-image".into())
            .spawn(move || {
                let active = || !cancel.is_cancelled() && Instant::now() < deadline;
                let own = |path| {
                    if !active() {
                        return Err(std::io::Error::other("clipboard image paste cancelled"));
                    }
                    sender
                        .send(Progress::Writing(path))
                        .map_err(std::io::Error::other)
                };
                let result = super::read_clipboard_images(active)
                    .and_then(|images| super::stage_images(images, own));
                #[cfg(target_os = "linux")]
                let result = result.or_else(|err| {
                    let png = super::try_wsl_clipboard_fallback(err, deadline, &cancel)?;
                    PastedImages::stage(png.as_slice(), ".png", own).map_err(PasteImageError::from)
                });
                drop(running);
                if sender.send(Progress::done(result, deadline)).is_ok() {
                    frames.schedule_frame();
                }
            })?;
        Ok(job)
    }
}

impl Drop for ImageWorker {
    fn drop(&mut self) {
        if let Some((cancel, done)) = &self.active {
            cancel.cancel();
            // Allow subprocess cleanup on exit without waiting for a stuck native clipboard.
            let _ = done.recv_timeout(Duration::from_millis(/*millis*/ 250));
        }
    }
}

impl ImageJob {
    pub(crate) fn new(deadline: Instant) -> (Self, mpsc::Sender<Progress>) {
        let cancel = CancellationToken::new();
        let (sender, response) = mpsc::channel();
        let job = Self {
            cancel: cancel.clone(),
            deadline,
            response,
            files: Vec::new(),
            _cancel: cancel.drop_guard(),
        };
        (job, sender)
    }

    pub(crate) fn poll(
        &mut self,
        frames: &FrameRequester,
    ) -> Option<Result<Vec<TempPath>, PasteImageError>> {
        if Instant::now() >= self.deadline {
            return Some(Err(PasteImageError::TimedOut));
        }
        frames.schedule_frame_in(self.deadline.saturating_duration_since(Instant::now()));
        loop {
            match self.response.try_recv() {
                Ok(Progress::Writing(path)) => self.files.push(path),
                Ok(Progress::Done(Ok(()))) => {
                    return Some(Ok(std::mem::take(&mut self.files)));
                }
                Ok(Progress::Done(Err(err))) => return Some(Err(err)),
                Err(mpsc::TryRecvError::Empty) => return None,
                Err(mpsc::TryRecvError::Disconnected) => {
                    return Some(Err(PasteImageError::IoError("image worker stopped".into())));
                }
            }
        }
    }
}
