#![cfg(test)]
//! Blockers affect all overlapping stages in a session, even on different turns.

use super::*;
use crate::elicitation::ElicitationService;
use pretty_assertions::assert_eq;

#[test]
fn pending_and_brief_blockers_affect_all_overlapping_stages() {
    let blockers = CriticalPathBlockers::default();
    let pauses = ElicitationService::new();
    let first = TurnTimingState::default();
    let second = TurnTimingState::default();
    let later = TurnTimingState::default();
    let exec = blockers.observe(&first, pauses.tool_results.subscribe());
    let unsupported = blockers.start(UnsupportedOperation);
    let pause = pauses.register();
    let wait = blockers.observe(&second, pauses.tool_results.subscribe());
    drop(blockers.start(UnattributedReview));
    drop(wait);
    drop((pause, unsupported));
    drop(exec);
    drop(blockers.observe(&later, pauses.tool_results.subscribe()));
    for turn in [first, second] {
        assert_eq!(
            turn.incomplete_reasons(),
            [UnattributedReview, UnsupportedOperation, Unclassified]
        );
    }
    assert!(later.incomplete_reasons().is_empty());
}

#[test]
fn cancellation_clears_only_the_cancelled_stage_or_blocker() {
    let blockers = CriticalPathBlockers::default();
    let pauses = ElicitationService::new();
    let cancelled = TurnTimingState::default();
    let waiting = TurnTimingState::default();
    let later = TurnTimingState::default();
    drop(blockers.observe(&cancelled, pauses.tool_results.subscribe()));
    let pending = blockers.start(UnattributedReview);
    drop(blockers.start(UnattributedReview));
    drop(blockers.observe(&waiting, pauses.tool_results.subscribe()));
    drop(pending);
    drop(blockers.observe(&later, pauses.tool_results.subscribe()));
    assert!(cancelled.incomplete_reasons().is_empty());
    assert_eq!(waiting.incomplete_reasons(), [UnattributedReview]);
    assert!(later.incomplete_reasons().is_empty());
}
