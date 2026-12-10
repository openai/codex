//! UI-owned editable value. Writes run in order, but reads always see the latest intent.
//! Only the last completion can surface an error or roll back the displayed value.

use crate::tui::FrameRequester;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use uuid::Uuid;

pub(crate) struct Edits<T> {
    confirmed: Option<T>,
    updates: watch::Sender<()>,
    // Keep superseded values until their echoes arrive or the last save settles.
    pending: Vec<Edit<T>>,
    previous: Option<JoinHandle<()>>,
    frames: FrameRequester,
}

struct Edit<T> {
    id: Uuid,
    value: T,
    acknowledged: bool,
}

#[derive(Debug)]
pub(crate) struct Saved {
    id: Uuid,
    updates: watch::Receiver<()>,
    result: Result<(), String>,
}

impl<T: Clone + PartialEq + Send + 'static> Edits<T> {
    pub(crate) fn new(
        confirmed: Option<T>,
        frames: FrameRequester,
        previous: Option<JoinHandle<()>>,
    ) -> Self {
        Self {
            confirmed,
            updates: watch::Sender::new(()),
            pending: Vec::new(),
            previous,
            frames,
        }
    }

    pub(crate) fn confirmed(&self) -> Option<&T> {
        self.confirmed.as_ref()
    }

    pub(crate) fn value(&self) -> Option<&T> {
        let latest = self.pending.last().map(|edit| &edit.value);
        latest.or(self.confirmed())
    }

    pub(crate) fn set<F>(
        &mut self,
        value: T,
        save: impl FnOnce(T) -> F,
        notify: impl FnOnce(Saved) + Send + 'static,
    ) where
        F: Future<Output = Result<(), String>> + Send + 'static,
    {
        let id = Uuid::new_v4();
        let write = save(value.clone());
        self.pending.push(Edit {
            id,
            value,
            acknowledged: false,
        });
        self.frames.schedule_frame();
        // Establish order on the UI thread. Spawn order alone does not guarantee poll order.
        let previous = self.previous.take();
        let updates = self.updates.clone();
        self.previous = Some(tokio::spawn(async move {
            if let Some(previous) = previous {
                let _ = previous.await;
            }
            // Updates while this write was queued cannot supersede it.
            let updates = updates.subscribe();
            notify(Saved {
                id,
                updates,
                result: write.await,
            });
        }));
    }

    /// Authoritative updates advance the rollback point without displacing pending input.
    pub(crate) fn observe(&mut self, confirmed: Option<T>) {
        // A first echo can confirm a write whose completion was overtaken by
        // another observation. A delayed echo of an acknowledged write cannot.
        if let Some(index) = self
            .pending
            .iter()
            .position(|edit| Some(&edit.value) == confirmed.as_ref())
        {
            if index + 1 < self.pending.len() {
                if !self.pending.remove(index).acknowledged {
                    self.confirmed = confirmed;
                    for edit in &mut self.pending[..index] {
                        edit.acknowledged = true;
                    }
                }
                return;
            }
            for edit in &mut self.pending {
                edit.acknowledged = true;
            }
        }
        self.updates.send_replace(());
        self.confirmed = confirmed;
        if self.pending.is_empty() {
            self.frames.schedule_frame();
        }
    }

    /// Retire a disconnected writer. Only unconfirmed input needs recovery.
    pub(crate) fn interrupt(mut self) -> (Option<T>, Option<T>) {
        let unconfirmed = self
            .pending
            .pop()
            .filter(|e| !e.acknowledged && Some(&e.value) != self.confirmed());
        (self.confirmed, unconfirmed.map(|e| e.value))
    }

    /// A save confirms its value only if no server update has overtaken it.
    pub(crate) fn finish(&mut self, saved: Saved) -> Option<Result<(), (T, String)>> {
        let index = self.pending.iter().position(|edit| edit.id == saved.id)?;
        let edit = &self.pending[index];
        let overtaken = saved.updates.has_changed().unwrap_or(true);
        if saved.result.is_ok() && !overtaken && !edit.acknowledged {
            self.confirmed = Some(edit.value.clone());
            for edit in &mut self.pending[..=index] {
                edit.acknowledged = true;
            }
        }
        if index + 1 < self.pending.len() {
            if saved.result.is_err() {
                self.pending.remove(index);
            }
            return None;
        }
        let latest = self.pending.pop()?;
        self.pending.clear();
        self.frames.schedule_frame();
        Some(saved.result.map_err(|error| (latest.value, error)))
    }
}

#[cfg(test)]
#[path = "edits_tests.rs"]
mod tests;
