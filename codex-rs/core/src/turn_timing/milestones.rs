//! Freezes the live Core turn path for a host-selected milestone. Claims are
//! serialized with phase transitions, while predicates and delivery run outside
//! the timing lock.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::time::Instant;

use codex_protocol::ThreadId;
use codex_protocol::items::AgentMessageContent;
use codex_protocol::items::TurnItem;
use codex_protocol::protocol::EventMsg;
use codex_turn_milestones::Watch;
use codex_utils_critical_path::CriticalPath;
use tokio_util::sync::CancellationToken;

use super::TurnProfileState;
use super::TurnTimingState;
use super::report;

pub use codex_analytics::TurnCriticalPath;
pub use codex_analytics::TurnCriticalPathDurations;
pub use codex_turn_milestones::AssistantText;
pub use codex_turn_milestones::AssistantTextCandidate;
pub use codex_turn_milestones::DirectAppsToolStart;
pub use codex_turn_milestones::MilestoneSourceId;
pub use codex_turn_milestones::MilestoneWatches;

pub type TurnMilestoneWatches = codex_turn_milestones::TurnMilestoneWatches<TurnCriticalPath>;
pub type MilestoneObservation = codex_turn_milestones::MilestoneObservation<TurnCriticalPath>;
pub(super) type ActiveMilestoneWatches =
    codex_turn_milestones::ActiveMilestoneWatches<TurnCriticalPath>;

impl TurnTimingState {
    pub(crate) fn bind_milestone_watches(&self, registration: &TurnMilestoneWatches) {
        if let Some(watches) = registration.take() {
            let _ = self.milestone_watches.set(Box::new(BoundMilestoneWatches {
                watches: *watches,
                sampled_text: Mutex::new(None),
            }));
        }
    }
}

struct MilestoneCapture<'a> {
    timing: &'a TurnTimingState,
    watches: &'a ActiveMilestoneWatches,
    thread_id: ThreadId,
    turn_id: &'a str,
    cancellation: &'a CancellationToken,
}

impl<'a> MilestoneCapture<'a> {
    fn new(
        timing: &'a TurnTimingState,
        thread_id: ThreadId,
        turn_id: &'a str,
        cancellation: &'a CancellationToken,
    ) -> Option<Self> {
        Some(Self {
            timing,
            watches: &timing.milestone_watches.get()?.watches,
            thread_id,
            turn_id,
            cancellation,
        })
    }

    fn capture<P>(
        &self,
        watch: &Watch<P>,
        clock: impl FnOnce() -> Instant,
        path_at: impl FnOnce(&TurnProfileState, Instant) -> Option<CriticalPath>,
        source: impl FnOnce() -> MilestoneSourceId,
    ) -> Option<MilestoneObservation> {
        let mut state = self.timing.profile_state();
        let cutoff = clock();
        let elapsed = cutoff.checked_duration_since(state.started_at?)?;
        if state.completed_profile.is_some()
            || state.last_transition_at.is_some_and(|at| cutoff < at)
            || state.last_milestone_at.is_some_and(|at| cutoff < at)
            || self.cancellation.is_cancelled()
            || !watch.try_claim()
        {
            return None;
        }
        state.last_milestone_at = Some(cutoff);
        let path = path_at(&state, cutoff);
        let critical_path = report::critical_path(&state, path.as_ref(), cutoff);
        drop(state);

        Some(MilestoneObservation {
            thread_id: self.thread_id,
            turn_id: self.turn_id.to_owned(),
            source: source(),
            cutoff,
            elapsed,
            critical_path,
        })
    }
}

#[derive(Debug)]
pub(super) struct BoundMilestoneWatches {
    watches: ActiveMilestoneWatches,
    sampled_text: Mutex<Option<SampledTextResponse>>,
}

impl BoundMilestoneWatches {
    fn sampled_text(&self) -> MutexGuard<'_, Option<SampledTextResponse>> {
        self.sampled_text
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

#[derive(Clone, Debug)]
struct ResponseOrigin {
    response_id: Option<Arc<str>>,
    cancellation: CancellationToken,
}

#[derive(Debug)]
struct SampledTextResponse {
    origin: ResponseOrigin,
    items: HashSet<String>,
}

/// The sampling loop drains its publications before another response takes ownership.
pub(crate) struct SampledTextScope<'a>(&'a BoundMilestoneWatches);

impl SampledTextScope<'_> {
    pub(crate) fn set_response_id(&self, response_id: Option<&str>) {
        if let Some(response) = self.0.sampled_text().as_mut() {
            response.origin.response_id = response_id.map(Arc::from);
        }
    }

    pub(crate) fn fill_response_id(&self, response_id: &str) {
        if let Some(response) = self.0.sampled_text().as_mut() {
            response
                .origin
                .response_id
                .get_or_insert_with(|| Arc::from(response_id));
        }
    }

    pub(crate) fn reset_for_retry(&self) {
        if let Some(response) = self.0.sampled_text().as_mut() {
            response.origin.response_id = None;
            response.items.clear();
        }
    }
}

impl Drop for SampledTextScope<'_> {
    fn drop(&mut self) {
        self.0.sampled_text().take();
    }
}

impl TurnTimingState {
    pub(crate) fn track_sampled_text(
        &self,
        cancellation: &CancellationToken,
    ) -> Option<SampledTextScope<'_>> {
        let bound = self.milestone_watches.get()?;
        bound.watches.assistant_text()?;
        let mut sampled_text = bound.sampled_text();
        debug_assert!(
            sampled_text.is_none(),
            "sampled text responses must publish in order"
        );
        *sampled_text = Some(SampledTextResponse {
            origin: ResponseOrigin {
                response_id: None,
                cancellation: cancellation.clone(),
            },
            items: HashSet::new(),
        });
        Some(SampledTextScope(bound))
    }

    /// Called when the sampler has the canonical item ID, including final-only items.
    pub(crate) fn remember_sampled_assistant_item(&self, item: &TurnItem) {
        if let TurnItem::AgentMessage(message) = item
            && let Some(bound) = self.milestone_watches.get()
            && bound.watches.assistant_text().is_some()
            && let Some(response) = bound.sampled_text().as_mut()
            && !response.items.contains(message.id.as_str())
        {
            response.items.insert(message.id.clone());
        }
    }

    pub(crate) fn match_published_assistant_text<'a>(
        &'a self,
        turn_id: &str,
        msg: &'a EventMsg,
    ) -> Option<MatchedAssistantText<'a>> {
        let bound = self.milestone_watches.get()?;
        let watch = bound.watches.assistant_text()?;
        let matches = |item_id: &'a str, text: &str| {
            if text.is_empty() {
                return None;
            }
            let origin = {
                let sampled_text = bound.sampled_text();
                let response = sampled_text.as_ref()?;
                if !response.items.contains(item_id) || response.origin.cancellation.is_cancelled()
                {
                    return None;
                }
                response.origin.clone()
            };
            watch
                .matches(AssistantTextCandidate {
                    text,
                    response_id: origin.response_id.as_deref(),
                    item_id,
                })
                .then_some(MatchedAssistantText {
                    bound,
                    origin,
                    item_id,
                })
        };
        let item = match msg {
            EventMsg::AgentMessageContentDelta(delta) if delta.turn_id == turn_id => {
                return matches(&delta.item_id, &delta.delta);
            }
            EventMsg::ItemStarted(event) if event.turn_id == turn_id => &event.item,
            EventMsg::ItemCompleted(event) if event.turn_id == turn_id => &event.item,
            _ => return None,
        };
        let TurnItem::AgentMessage(message) = item else {
            return None;
        };
        message
            .content
            .iter()
            .find_map(|AgentMessageContent::Text { text }| matches(&message.id, text))
    }
}

pub(crate) struct MatchedAssistantText<'a> {
    bound: &'a BoundMilestoneWatches,
    origin: ResponseOrigin,
    item_id: &'a str,
}

impl MatchedAssistantText<'_> {
    pub(crate) fn capture(
        &self,
        timing: &TurnTimingState,
        thread_id: ThreadId,
        turn_id: &str,
    ) -> Option<MilestoneObservation> {
        let capture = MilestoneCapture::new(timing, thread_id, turn_id, &self.origin.cancellation)?;
        let watch = capture.watches.assistant_text()?;
        capture.capture(watch, Instant::now, TurnProfileState::path_at, || {
            MilestoneSourceId::AssistantText {
                response_id: self.origin.response_id.as_deref().map(str::to_owned),
                item_id: self.item_id.to_owned(),
            }
        })
    }

    pub(crate) fn deliver(self, observation: MilestoneObservation) {
        self.bound.sampled_text().take();
        self.bound.watches.deliver(observation);
    }
}

pub(crate) struct DirectToolStartCandidate<'a> {
    pub thread_id: ThreadId,
    pub turn_id: &'a str,
    pub call_id: &'a str,
    pub resource_uri: &'a str,
}

impl TurnTimingState {
    pub(crate) fn has_pending_direct_apps_tool_start(&self) -> bool {
        self.milestone_watches
            .get()
            .is_some_and(|bound| bound.watches.direct_apps_tool_start().is_some())
    }

    pub(crate) fn observe_direct_apps_tool_start(
        &self,
        candidate: DirectToolStartCandidate<'_>,
        cancellation: &CancellationToken,
    ) {
        let Some(capture) =
            MilestoneCapture::new(self, candidate.thread_id, candidate.turn_id, cancellation)
        else {
            return;
        };
        let Some(watch) = capture.watches.direct_apps_tool_start() else {
            return;
        };
        if watch.matches(candidate.resource_uri)
            && let Some(observation) = capture.capture(
                watch,
                Instant::now,
                |state, cutoff| {
                    state.path.as_ref()?;
                    self.direct_tool_timings
                        .owner_for_turn(candidate.call_id, candidate.turn_id)?
                        .snapshot_at(cutoff)
                },
                || MilestoneSourceId::DirectToolStart {
                    call_id: candidate.call_id.to_owned(),
                    resource_uri: candidate.resource_uri.to_owned(),
                },
            )
        {
            capture.watches.deliver(observation);
        }
    }
}

#[cfg(test)]
#[path = "milestones_tests.rs"]
mod tests;
