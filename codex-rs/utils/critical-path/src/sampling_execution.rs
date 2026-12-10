//! Request engine totals may describe only an intact sampling interval.
//! Missing measurements and clipped intervals never become proportional estimates.

use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;
use std::time::Instant;

/// Engine time to first token and time from first to last token, not extra leaves.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EngineTiming {
    pub ttft: Duration,
    pub generation: Duration,
}

/// Shared observation for a sampling phase and any snapshots of its dependency path.
#[derive(Clone, Debug)]
pub struct SamplingExecution {
    start: Instant,
    completed: Arc<OnceLock<(Instant, Option<EngineTiming>)>>,
}

impl SamplingExecution {
    pub fn new(start: Instant) -> Self {
        Self {
            start,
            completed: Arc::new(OnceLock::new()),
        }
    }

    /// Freeze at phase completion. Failed, retried or unmeasured requests pass None.
    pub fn complete(&self, end: Instant, timing: Option<EngineTiming>) {
        let _ = self.completed.set((end, timing));
    }

    pub(super) fn timing(&self, start: Instant, end: Instant) -> Option<EngineTiming> {
        let (completed, timing) = self.completed.get()?;
        let timing = (*timing)?;
        if start != self.start
            || end != *completed
            || timing.ttft.checked_add(timing.generation)? > end.checked_duration_since(start)?
        {
            return None;
        }
        Some(timing)
    }
}
