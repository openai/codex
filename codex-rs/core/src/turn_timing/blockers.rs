//! Observes session-wide blockers that may make a turn's critical path incomplete.
//! A blocker can outlive its originating turn, so a later stage can observe it.

use super::TurnTimingState;
use codex_analytics::IncompleteReason;
use codex_analytics::IncompleteReason::UnattributedReview;
use codex_analytics::IncompleteReason::Unclassified;
use codex_analytics::IncompleteReason::UnsupportedOperation;
use tokio::sync::watch;

#[derive(Default)]
pub(crate) struct CriticalPathBlockers {
    reviews: watch::Sender<usize>,
    unsupported: watch::Sender<usize>,
    unclassified: watch::Sender<usize>,
}

impl CriticalPathBlockers {
    pub(crate) fn start(&self, reason: IncompleteReason) -> Blocker {
        let count = match reason {
            UnattributedReview => &self.reviews,
            UnsupportedOperation => &self.unsupported,
            _ => &self.unclassified,
        };
        count.send_modify(|n| *n += 1);
        Blocker(count.clone())
    }

    pub(crate) fn observe<'a>(
        &self,
        timing: &'a TurnTimingState,
        paused: watch::Receiver<bool>,
    ) -> Observation<'a> {
        Observation {
            timing,
            paused,
            counts: [
                (UnattributedReview, self.reviews.subscribe()),
                (UnsupportedOperation, self.unsupported.subscribe()),
                (Unclassified, self.unclassified.subscribe()),
            ],
        }
    }
}

pub(crate) struct Blocker(watch::Sender<usize>);

impl Drop for Blocker {
    fn drop(&mut self) {
        self.0.send_modify(|n| *n -= 1);
    }
}

pub(crate) struct Observation<'a> {
    timing: &'a TurnTimingState,
    paused: watch::Receiver<bool>,
    counts: [(IncompleteReason, watch::Receiver<usize>); 3],
}

impl Drop for Observation<'_> {
    fn drop(&mut self) {
        // Fresh, unread subscriptions detect both already-open blockers and
        // transitions, including blockers that cleared before result delivery.
        for (reason, count) in &self.counts {
            let active = count.borrow();
            if *active > 0 || active.has_changed() {
                self.timing.invalidate_critical_path(&[*reason]);
            }
        }
        // Session pauses can be human prompts or automated MCP reviews.
        let paused = self.paused.borrow();
        if *paused || paused.has_changed() {
            self.timing.invalidate_critical_path(&[Unclassified]);
        }
    }
}

#[cfg(test)]
#[path = "blockers_tests.rs"]
mod tests;
