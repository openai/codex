#![cfg(test)]

use super::*;
use crate::turn_timing::TurnProfilePhase;
use codex_analytics::IncompleteReason;
use codex_utils_critical_path::WorkKind;
use pretty_assertions::assert_eq;
use std::time::Duration;

fn bind_watches<'a>(
    timing: &'a TurnTimingState,
    cancellation: &'a CancellationToken,
) -> MilestoneCapture<'a> {
    timing.bind_milestone_watches(&TurnMilestoneWatches::new(
        MilestoneWatches {
            assistant_text: Some(AssistantText::new(|_| true)),
            direct_apps_tool_start: Some(DirectAppsToolStart::new(|_| true)),
        },
        |_| {},
    ));
    MilestoneCapture::new(timing, ThreadId::new(), "turn", cancellation).unwrap()
}

fn text() -> MilestoneSourceId {
    MilestoneSourceId::AssistantText {
        response_id: Some("response-b".to_owned()),
        item_id: "message".to_owned(),
    }
}

fn breakdown(sampling_ms: u64, tools_ms: u64) -> TurnCriticalPath {
    TurnCriticalPath::Complete(TurnCriticalPathDurations {
        duration_ms: sampling_ms + tools_ms,
        inference_ms: sampling_ms,
        sampling_ms,
        sampling_engine_ttft_ms: None,
        sampling_engine_generation_ms: None,
        compaction_ms: 0,
        auto_review_ms: 0,
        auto_review_overhead_ms: Some(0),
        user_wait_ms: 0,
        tools_ms,
        overhead_ms: 0,
        unknown_ms: 0,
    })
}

#[test]
fn round_b_cutoff_includes_round_a_and_joined_tool_work() {
    let timing = TurnTimingState::default();
    let start = Instant::now();
    let at = |ms| start + Duration::from_millis(ms);
    timing.enable_critical_path();
    {
        let mut state = timing.profile_state();
        state.start(start);
        assert!(state.begin_sampling(start).is_some());
        state.end_phase(at(40), TurnProfilePhase::Sampling);
        assert!(state.begin_tool_blocking(at(40)));
        state.tool_dependency = state
            .path_at(at(40))
            .map(|prefix| prefix.work(at(40), at(70), WorkKind::Tools));
        state.end_phase(at(70), TurnProfilePhase::ToolBlocking);
        assert!(state.begin_sampling(at(70)).is_some());
    }
    let cancellation = CancellationToken::new();
    let capture = bind_watches(&timing, &cancellation);
    let watch = capture.watches.assistant_text().unwrap();
    let captured = capture
        .capture(watch, || at(90), TurnProfileState::path_at, text)
        .unwrap();
    {
        let mut state = timing.profile_state();
        state.end_phase(at(130), TurnProfilePhase::Sampling);
        assert_eq!(
            state.complete(at(130)).critical_path,
            breakdown(/*sampling_ms*/ 100, /*tools_ms*/ 30)
        );
    }
    assert_eq!(
        captured,
        MilestoneObservation {
            thread_id: capture.thread_id,
            turn_id: "turn".to_owned(),
            source: text(),
            cutoff: at(90),
            elapsed: Duration::from_millis(90),
            critical_path: breakdown(/*sampling_ms*/ 60, /*tools_ms*/ 30),
        }
    );
}

#[test]
fn stale_and_cancelled_candidates_leave_the_second_source_available() {
    let timing = TurnTimingState::default();
    let start = Instant::now();
    let at = |ms| start + Duration::from_millis(ms);
    timing.enable_critical_path();
    timing.profile_state().start(start);
    assert!(timing.profile_state().begin_sampling(start).is_some());
    let cancellation = CancellationToken::new();
    let capture = bind_watches(&timing, &cancellation);
    let watch = capture.watches.direct_apps_tool_start().unwrap();
    let tool = || MilestoneSourceId::DirectToolStart {
        call_id: "call".to_owned(),
        resource_uri: "app://send".to_owned(),
    };
    let first = capture
        .capture(watch, || at(20), TurnProfileState::path_at, tool)
        .unwrap();
    assert!(
        capture
            .capture(watch, || at(25), TurnProfileState::path_at, tool)
            .is_none()
    );

    let watch = capture.watches.assistant_text().unwrap();
    assert!(
        capture
            .capture(watch, || at(10), TurnProfileState::path_at, text)
            .is_none()
    );
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let rejected = MilestoneCapture {
        cancellation: &cancelled,
        ..capture
    };
    assert!(
        rejected
            .capture(watch, || at(26), TurnProfileState::path_at, text)
            .is_none()
    );

    timing.invalidate_critical_path(&[IncompleteReason::UnsupportedOperation]);
    assert_eq!(
        capture.capture(watch, || at(30), TurnProfileState::path_at, text),
        Some(MilestoneObservation {
            thread_id: capture.thread_id,
            turn_id: "turn".to_owned(),
            source: text(),
            cutoff: at(30),
            elapsed: Duration::from_millis(30),
            critical_path: TurnCriticalPath::Incomplete(vec![
                IncompleteReason::UnsupportedOperation
            ]),
        })
    );
    assert_eq!(
        first.critical_path,
        breakdown(/*sampling_ms*/ 20, /*tools_ms*/ 0)
    );
}

#[test]
fn capture_disabled_still_records_elapsed_time() {
    let timing = TurnTimingState::default();
    let start = Instant::now();
    timing.profile_state().start(start);
    let cancellation = CancellationToken::new();
    let capture = bind_watches(&timing, &cancellation);
    let watch = capture.watches.assistant_text().unwrap();
    let cutoff = start + Duration::from_millis(10);
    assert_eq!(
        capture.capture(watch, || cutoff, TurnProfileState::path_at, text),
        Some(MilestoneObservation {
            thread_id: capture.thread_id,
            turn_id: "turn".to_owned(),
            source: text(),
            cutoff,
            elapsed: Duration::from_millis(10),
            critical_path: TurnCriticalPath::Disabled,
        })
    );
}
