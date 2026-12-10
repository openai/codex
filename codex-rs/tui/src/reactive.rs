//! Locally readable bindings for asynchronous, read-only data.
//!
//! Bind during view preparation, never during painting. Equal keys share work.
//! Include the backend and all inputs that change the result in the key and
//! scope the owner to the authenticated session. Dropping the last binding
//! (including the cache's) cancels the read.

use crate::tui::FrameRequester;
pub(crate) mod edits;

use std::collections::VecDeque;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use tokio::time::Instant;

const RETAINED_READS: usize = 8;
const FRESH_FOR: Duration = Duration::from_secs(15);

struct Snapshot<T> {
    value: Option<Arc<T>>,
    completed: Option<(Instant, Result<Arc<T>, String>)>,
}

/// One generation of a read. Late replies only update their own binding.
pub(crate) struct Resource<T>(watch::Receiver<Snapshot<T>>);

impl<T> Clone for Resource<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T> Resource<T> {
    /// Keep the last good value visible during refresh and on failure.
    pub(crate) fn snapshot(&self) -> Option<Arc<T>> {
        self.0.borrow().value.clone()
    }

    /// For background consumers that need fresh data, such as paging cursors.
    pub(crate) async fn ready(&mut self) -> Result<Arc<T>, String> {
        loop {
            if let Some((_, result)) = &self.0.borrow_and_update().completed {
                return result.clone();
            }
            self.0
                .changed()
                .await
                .map_err(|_| "Background read stopped".to_owned())?;
        }
    }
}

/// Bounded recent reads. Live views can retain a binding beyond eviction.
pub(crate) struct Resources<K, T>(VecDeque<(K, Resource<T>)>);

impl<K, T> Default for Resources<K, T> {
    fn default() -> Self {
        Self(VecDeque::new())
    }
}

impl<K: Eq, T: Send + Sync + 'static> Resources<K, T> {
    pub(crate) fn clear(&mut self) {
        self.0.clear();
    }

    pub(crate) fn retain(&mut self, mut keep: impl FnMut(&K) -> bool) {
        self.0.retain(|(key, _)| keep(key));
    }

    pub(crate) fn bind(
        &mut self,
        key: K,
        frames: FrameRequester,
        load: impl Future<Output = Result<T, String>> + Send + 'static,
    ) -> Resource<T> {
        // A cache must not keep superseded reads alive on a serial backend.
        // Completed entries remain warm. Independent consumers still own their reads.
        self.0
            .retain(|(k, read)| *k == key || read.0.borrow().completed.is_some());
        let mut value = None;
        if let Some(index) = self.0.iter().position(|(k, _)| *k == key)
            && let Some((_, current)) = self.0.remove(index)
        {
            let reuse = match &current.0.borrow().completed {
                Some((at, _)) => at.elapsed() < FRESH_FOR,
                None => current.0.has_changed().is_ok(),
            };
            if reuse {
                self.0.push_front((key, current.clone()));
                return current;
            }
            value = current.snapshot();
        }
        let (tx, rx) = watch::channel(Snapshot {
            value,
            completed: None,
        });
        let resource = Resource(rx);
        self.0.push_front((key, resource.clone()));
        self.0.truncate(RETAINED_READS);
        tokio::spawn(async move {
            let result = tokio::select! {
                biased;
                _ = tx.closed() => return,
                result = load => result.map(Arc::new),
            };
            tx.send_modify(|state| {
                if let Ok(value) = &result {
                    state.value = Some(value.clone());
                }
                state.completed = Some((Instant::now(), result));
            });
            frames.schedule_frame();
        });
        resource
    }
}

#[cfg(test)]
#[path = "reactive_tests.rs"]
mod tests;
