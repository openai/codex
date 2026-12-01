//! One optional watch per milestone source on a turn. The caller evaluates a
//! predicate before taking its timing lock, claims the watch while freezing
//! the snapshot, and delivers the owned observation after releasing the lock.

use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use codex_protocol::ThreadId;

/// Assistant text at publication, with its stream or finalized item identity.
#[derive(Clone, Copy)]
pub struct AssistantTextCandidate<'a> {
    pub text: &'a str,
    pub response_id: Option<&'a str>,
    pub item_id: &'a str,
}

/// Host predicates should be fast and side-effect free. Concurrent candidates
/// may both pass a predicate before one claims the watch.
#[derive(Default)]
pub struct MilestoneWatches {
    pub assistant_text: Option<AssistantText>,
    pub direct_apps_tool_start: Option<DirectAppsToolStart>,
}

pub struct AssistantText(Box<dyn Fn(AssistantTextCandidate<'_>) -> bool + Send + Sync>);

impl AssistantText {
    pub fn new(
        predicate: impl Fn(AssistantTextCandidate<'_>) -> bool + Send + Sync + 'static,
    ) -> Self {
        Self(Box::new(predicate))
    }
}

/// Matches the resolved resource URI at direct Apps dispatch.
pub struct DirectAppsToolStart(Box<dyn Fn(&str) -> bool + Send + Sync>);

impl DirectAppsToolStart {
    pub fn new(predicate: impl Fn(&str) -> bool + Send + Sync + 'static) -> Self {
        Self(Box::new(predicate))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MilestoneSourceId {
    AssistantText {
        response_id: Option<String>,
        item_id: String,
    },
    DirectToolStart {
        call_id: String,
        resource_uri: String,
        /// Local stream identity for correlation when the provider response ID arrives later.
        response_attempt_id: Option<u64>,
    },
}

/// Timing through the source cutoff, owned independently of the running turn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MilestoneObservation<T> {
    pub thread_id: ThreadId,
    pub turn_id: String,
    pub source: MilestoneSourceId,
    /// Monotonic and meaningful only in the current process.
    pub cutoff: Instant,
    pub elapsed: Duration,
    pub critical_path: T,
}

/// Attach a fresh registration to each opted-in turn's input extension data.
/// Only the first regular turn to bind the registration uses its watches.
#[derive(Debug)]
pub struct TurnMilestoneWatches<T>(Mutex<Option<Box<ActiveMilestoneWatches<T>>>>);

/// Watches and observer owned by the turn that took the registration.
pub struct ActiveMilestoneWatches<T> {
    assistant_text: Option<Watch<AssistantText>>,
    direct_apps_tool_start: Option<Watch<DirectAppsToolStart>>,
    observer: Box<dyn Fn(MilestoneObservation<T>) + Send + Sync>,
}

impl<T> std::fmt::Debug for ActiveMilestoneWatches<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ActiveMilestoneWatches")
            .finish_non_exhaustive()
    }
}

impl<T> TurnMilestoneWatches<T> {
    /// The observer runs synchronously outside the timing locks. It should
    /// return promptly and queue any asynchronous work.
    pub fn new(
        watches: MilestoneWatches,
        observer: impl Fn(MilestoneObservation<T>) + Send + Sync + 'static,
    ) -> Self {
        Self(Mutex::new(Some(Box::new(ActiveMilestoneWatches {
            assistant_text: watches.assistant_text.map(Watch::new),
            direct_apps_tool_start: watches.direct_apps_tool_start.map(Watch::new),
            observer: Box::new(observer),
        }))))
    }

    /// Transfers this registration to at most one turn.
    pub fn take(&self) -> Option<Box<ActiveMilestoneWatches<T>>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }
}

impl<T> ActiveMilestoneWatches<T> {
    pub fn assistant_text(&self) -> Option<&Watch<AssistantText>> {
        self.assistant_text
            .as_ref()
            .filter(|watch| watch.is_pending())
    }

    pub fn direct_apps_tool_start(&self) -> Option<&Watch<DirectAppsToolStart>> {
        self.direct_apps_tool_start
            .as_ref()
            .filter(|watch| watch.is_pending())
    }

    pub fn deliver(&self, observation: MilestoneObservation<T>) {
        (self.observer)(observation);
    }
}

/// A configured predicate and its independent one-shot latch.
pub struct Watch<P> {
    predicate: P,
    pending: AtomicBool,
}

impl<P> Watch<P> {
    fn new(predicate: P) -> Self {
        Self {
            predicate,
            pending: AtomicBool::new(true),
        }
    }

    fn is_pending(&self) -> bool {
        self.pending.load(Ordering::Relaxed)
    }

    /// Claim a matching candidate under the caller's timing lock, after
    /// validating its cutoff. The latch only arbitrates ownership.
    pub fn try_claim(&self) -> bool {
        self.pending.swap(false, Ordering::Relaxed)
    }
}

impl Watch<AssistantText> {
    pub fn matches(&self, candidate: AssistantTextCandidate<'_>) -> bool {
        (self.predicate.0)(candidate)
    }
}

impl Watch<DirectAppsToolStart> {
    pub fn matches(&self, resource_uri: &str) -> bool {
        (self.predicate.0)(resource_uri)
    }
}

#[cfg(test)]
#[path = "milestones_tests.rs"]
mod tests;
