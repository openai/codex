//! One in-flight file read per view. Publish its result before requesting a redraw.

use std::time::Duration;
use std::time::Instant;
use tokio::sync::oneshot;

use crate::tui::FrameRequester;

pub(crate) struct ImageLoader<T> {
    pending: Option<oneshot::Receiver<Option<T>>>,
    denied_at: Option<Instant>,
}

impl<T> Default for ImageLoader<T> {
    fn default() -> Self {
        Self {
            pending: None,
            denied_at: None,
        }
    }
}

impl<T: Send + 'static> ImageLoader<T> {
    pub(crate) fn is_loading(&self) -> bool {
        self.pending.is_some()
    }

    /// Avoid rechecking a refused workspace on every keystroke.
    pub(crate) fn recently_denied(&self) -> bool {
        self.denied_at
            .is_some_and(|t| t.elapsed() < Duration::from_secs(/*secs*/ 5))
    }

    pub(crate) fn poll(&mut self) -> Option<T> {
        let result = self.pending.as_mut()?.try_recv();
        if matches!(result, Err(oneshot::error::TryRecvError::Empty)) {
            return None;
        }
        self.pending = None;
        let image = result.ok()?;
        if image.is_none() {
            self.denied_at = Some(Instant::now());
        }
        image
    }

    pub(crate) fn start(
        &mut self,
        frames: &FrameRequester,
        allowed: impl Future<Output = bool> + Send + 'static,
        load: impl FnOnce() -> T + Send + 'static,
    ) {
        if self.pending.is_some() {
            return;
        }
        let (tx, rx) = oneshot::channel();
        self.pending = Some(rx);
        let frames = frames.clone();
        tokio::spawn(async move {
            if !allowed.await {
                if tx.send(None).is_ok() {
                    frames.schedule_frame();
                }
                return;
            }
            tokio::task::spawn_blocking(move || {
                if !tx.is_closed() && tx.send(Some(load())).is_ok() {
                    frames.schedule_frame();
                }
            });
        });
    }
}
