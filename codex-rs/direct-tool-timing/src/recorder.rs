//! Records direct-tool invocations, automated reviews, human waits, and batch completion.
//!
//! Prefixes and dependency paths can contain any work kind; this recorder adds tool and
//! review and human-wait intervals, or Unknown for a dependency wait whose history is unavailable.
//! Review callbacks must retain their invocation guard and bracket blocking automated
//! reviews with the review guard's lifetime. Runtime lookup retains weak owners;
//! execution-lock admission timing is separate.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Instant;

mod runtime;
pub use runtime::AdmittedToolTiming;
pub use runtime::ToolAdmission;
pub use runtime::ToolGateTiming;

use codex_utils_critical_path::CriticalPath;
use codex_utils_critical_path::ReviewExecution;
use codex_utils_critical_path::WorkKind;

/// Completion time and dependency history for one direct invocation.
#[derive(Clone, Debug)]
pub struct CompletedWork {
    pub ended_at: Instant,
    pub path: Option<CriticalPath>,
}

/// Tracks the last-finishing invocation after every invocation in a batch completes.
#[derive(Clone, Default)]
pub struct ToolBatchTiming(Arc<Mutex<BatchState>>);

#[derive(Default)]
struct BatchState {
    pending: usize,
    latest: Option<CompletedWork>,
}

impl ToolBatchTiming {
    /// Returns the batch result only when no invocation remains active.
    pub fn completed(&self) -> Option<CompletedWork> {
        let state = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (state.pending == 0).then(|| state.latest.clone()).flatten()
    }

    fn started(&self) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pending += 1;
    }

    fn record(&self, work: CompletedWork) {
        let mut state = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.pending -= 1;
        if state
            .latest
            .as_ref()
            .is_none_or(|previous| previous.ended_at < work.ended_at)
        {
            state.latest = Some(work);
        }
    }
}

/// Owns direct invocations; duplicate external call IDs invalidate attribution.
#[derive(Clone, Default)]
pub struct DirectToolTimings(Arc<Mutex<State>>);

impl std::fmt::Debug for DirectToolTimings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DirectToolTimings").finish_non_exhaustive()
    }
}

#[derive(Default)]
struct State {
    calls: HashMap<String, Vec<DirectToolInvocation>>,
}

struct DirectToolInvocation {
    runtime_owner: Option<(String, std::sync::Weak<ToolTimingGuard>)>,
    identity: Arc<()>,
    path: Option<CriticalPath>,
    segment_started_at: Instant,
    active_auto_reviews: Vec<ReviewExecution>,
    active_user_waits: usize,
    batch: ToolBatchTiming,
}

/// Finishes this invocation on drop; later blocking-guard drops cannot affect another call.
pub struct ToolTimingGuard {
    identity: Arc<()>,
    timings: DirectToolTimings,
    call_id: String,
}

#[derive(Clone, Copy)]
enum BlockingKind {
    AutoReview,
    UserWait,
}

/// Records a blocking interval until dropped; user waits take precedence over reviews.
pub struct ToolBlockingTimingGuard {
    kind: BlockingKind,
    review: Option<ReviewExecution>,
    identity: Arc<()>,
    timings: DirectToolTimings,
    call_id: String,
}

impl DirectToolInvocation {
    fn path_at(&self, path: CriticalPath, now: Instant) -> CriticalPath {
        // A human answer can block an automated review. Attribute that overlap once,
        // to the human wait; all remaining invocation time is elapsed tool work.
        let kind = if self.active_user_waits > 0 {
            WorkKind::UserWait
        } else if !self.active_auto_reviews.is_empty() {
            WorkKind::AutoReview
        } else {
            WorkKind::Tools
        };
        if matches!(kind, WorkKind::AutoReview) {
            path.auto_review(
                self.segment_started_at,
                now,
                self.active_auto_reviews.clone(),
            )
        } else {
            path.work(self.segment_started_at, now, kind)
        }
    }

    fn record_until(&mut self, now: Instant) {
        self.path = self.path.take().map(|path| self.path_at(path, now));
        self.segment_started_at = now;
    }

    fn join(&mut self, start: Instant, end: Instant, dependency: Option<CriticalPath>) {
        self.record_until(start);
        self.path = self.path.take().map(|path| match dependency {
            Some(dependency) => path.join(start, end, dependency),
            None => path.work(start, end, WorkKind::Unknown),
        });
        self.segment_started_at = end;
    }
}

impl DirectToolTimings {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Starts an invocation with its causal prefix, or no attribution when unavailable.
    pub fn start_direct_call(
        &self,
        call_id: &str,
        batch: ToolBatchTiming,
        started_at: Instant,
        prefix: Option<CriticalPath>,
    ) -> ToolTimingGuard {
        batch.started();
        let path = prefix.map(|path| {
            let previous = path.end().unwrap_or(started_at);
            path.work(previous, started_at, WorkKind::Tools)
        });
        let identity = Arc::new(());
        let mut state = self.state();
        let calls = state.calls.entry(call_id.to_string()).or_default();
        let path = if calls.is_empty() {
            path
        } else {
            // External call IDs are not guaranteed unique. Keep each guard's
            // completion separate, but do not guess which invocation a lookup names.
            for work in calls.iter_mut() {
                work.path = None;
            }
            None
        };
        calls.push(DirectToolInvocation {
            runtime_owner: None,
            identity: Arc::clone(&identity),
            path,
            segment_started_at: started_at,
            active_auto_reviews: Vec::new(),
            active_user_waits: 0,
            batch,
        });
        ToolTimingGuard {
            identity,
            timings: self.clone(),
            call_id: call_id.to_string(),
        }
    }

    /// Records a dependency wait for a unique call ID; missing history becomes unknown time.
    pub fn join(
        &self,
        call_id: &str,
        start: Instant,
        end: Instant,
        dependency: Option<CriticalPath>,
    ) {
        if let Some(work) = self.state().unique_work(call_id) {
            work.join(start, end, dependency);
        }
    }

    pub fn start_turn_direct_call(
        &self,
        call_id: &str,
        turn_id: &str,
        batch: ToolBatchTiming,
        started_at: Instant,
        prefix: Option<CriticalPath>,
    ) -> Arc<ToolTimingGuard> {
        let work = Arc::new(self.start_direct_call(call_id, batch, started_at, prefix));
        let mut state = self.state();
        if let Some(invocation) = state.calls.get_mut(call_id).and_then(|calls| {
            calls
                .iter_mut()
                .find(|invocation| Arc::ptr_eq(&invocation.identity, &work.identity))
        }) {
            invocation.runtime_owner = Some((turn_id.to_owned(), Arc::downgrade(&work)));
        }
        work
    }

    pub fn start_review_for_turn(
        &self,
        call_id: &str,
        turn_id: &str,
    ) -> Option<ToolBlockingTimingGuard> {
        self.owner_for_turn(call_id, turn_id)?.start_review()
    }

    pub fn owner_for_turn(&self, call_id: &str, turn_id: &str) -> Option<Arc<ToolTimingGuard>> {
        let mut state = self.state();
        let (owner_turn, owner) = state.unique_work(call_id)?.runtime_owner.as_ref()?;
        if owner_turn != turn_id {
            return None;
        }
        // Retain the invocation identity across registry unlock and later ID reuse.
        owner.upgrade()
    }

    fn finish(&self, call_id: &str, identity: &Arc<()>) -> Option<CompletedWork> {
        let mut state = self.state();
        let calls = state.calls.get_mut(call_id)?;
        let index = calls
            .iter()
            .position(|work| Arc::ptr_eq(&work.identity, identity))?;
        let mut work = calls.swap_remove(index);
        if calls.is_empty() {
            state.calls.remove(call_id);
        }
        let ended_at = Instant::now();
        work.record_until(ended_at);
        for review in &work.active_auto_reviews {
            review.seal();
        }
        let completed = CompletedWork {
            ended_at,
            path: work.path,
        };
        work.batch.record(completed.clone());
        Some(completed)
    }
}

impl State {
    fn unique_work(&mut self, call_id: &str) -> Option<&mut DirectToolInvocation> {
        let [work] = self.calls.get_mut(call_id)?.as_mut_slice() else {
            return None;
        };
        Some(work)
    }
}

impl ToolTimingGuard {
    /// Projects this invocation's current phase through the cutoff without finishing it.
    /// A cutoff before the current phase cannot be projected from the live state.
    pub fn snapshot_at(&self, cutoff: Instant) -> Option<CriticalPath> {
        let state = self.timings.state();
        let work = state
            .calls
            .get(&self.call_id)?
            .iter()
            .find(|work| Arc::ptr_eq(&work.identity, &self.identity))?;
        if cutoff < work.segment_started_at {
            return None;
        }
        let path = work.path.clone()?;
        Some(work.path_at(path, cutoff))
    }

    /// Starts a review only for this invocation, including after external call ID reuse.
    pub fn start_review(&self) -> Option<ToolBlockingTimingGuard> {
        self.start_blocking(BlockingKind::AutoReview)
    }

    /// Starts a human wait for this invocation, taking precedence over automated review.
    pub fn start_user_wait(&self) -> Option<ToolBlockingTimingGuard> {
        self.start_blocking(BlockingKind::UserWait)
    }

    fn start_blocking(&self, kind: BlockingKind) -> Option<ToolBlockingTimingGuard> {
        let mut state = self.timings.state();
        let work = state
            .calls
            .get_mut(&self.call_id)?
            .iter_mut()
            .find(|work| Arc::ptr_eq(&work.identity, &self.identity))?;
        work.record_until(Instant::now());
        let review = match kind {
            BlockingKind::AutoReview => {
                let review = ReviewExecution::default();
                work.active_auto_reviews.push(review.clone());
                Some(review)
            }
            BlockingKind::UserWait => {
                work.active_user_waits += 1;
                None
            }
        };
        Some(ToolBlockingTimingGuard {
            kind,
            review,
            identity: Arc::clone(&self.identity),
            timings: self.timings.clone(),
            call_id: self.call_id.clone(),
        })
    }

    /// Completes this invocation once; subsequent calls and drop have no effect.
    pub fn finish(&self) -> Option<CompletedWork> {
        self.timings.finish(&self.call_id, &self.identity)
    }
}

impl Drop for ToolTimingGuard {
    fn drop(&mut self) {
        self.finish();
    }
}

impl ToolBlockingTimingGuard {
    /// Returns the observer for this exact review; human waits have no observer.
    /// Call before submitting child work, including when a cached review runs no child.
    pub fn review_execution(&self) -> Option<ReviewExecution> {
        let review = self.review.as_ref()?;
        review.observe();
        Some(review.clone())
    }
}

impl Drop for ToolBlockingTimingGuard {
    fn drop(&mut self) {
        if let Some(review) = &self.review {
            review.seal();
        }
        if let Some(calls) = self.timings.state().calls.get_mut(&self.call_id)
            && let Some(work) = calls
                .iter_mut()
                .find(|work| Arc::ptr_eq(&work.identity, &self.identity))
        {
            work.record_until(Instant::now());
            match self.kind {
                BlockingKind::AutoReview => {
                    work.active_auto_reviews
                        .retain(|review| Some(review) != self.review.as_ref());
                }
                BlockingKind::UserWait => {
                    work.active_user_waits = work.active_user_waits.saturating_sub(1);
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "direct_tool_timing_tests.rs"]
mod tests;
