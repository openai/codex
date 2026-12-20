use super::ToolBatchTiming;
use codex_analytics::IncompleteReason;
use codex_analytics::IncompleteReason::*;
use codex_analytics::TurnCriticalPath;
use codex_analytics::TurnProfile;
use codex_protocol::items::AgentMessageItem;
use codex_protocol::items::TurnItem;
use codex_protocol::models::ContentItem;
use codex_protocol::models::FunctionCallOutputPayload;
use codex_protocol::models::ResponseItem;
use codex_utils_critical_path::CriticalPath;
use codex_utils_critical_path::PathDurations;
use codex_utils_critical_path::WorkKind;
use pretty_assertions::assert_eq;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use super::TurnProfilePhase;
use super::TurnProfileState;
use super::TurnTimingState;
use super::response_item_records_turn_ttft;
use crate::ResponseEvent;

impl TurnTimingState {
    pub(crate) fn incomplete_reasons(&self) -> Vec<IncompleteReason> {
        self.profile_state().incomplete_reasons.clone()
    }
}

#[tokio::test]
async fn turn_timing_state_records_ttft_only_once_per_turn() {
    let state = TurnTimingState::default();
    assert_eq!(
        state
            .record_ttft_for_response_event(&ResponseEvent::OutputTextDelta("hi".to_string()))
            .await,
        None
    );

    state.mark_turn_started(Instant::now()).await;
    assert_eq!(
        state
            .record_ttft_for_response_event(&ResponseEvent::Created {
                response_id: None,
                cyber_access_program: None
            })
            .await,
        None
    );
    assert!(
        state
            .record_ttft_for_response_event(&ResponseEvent::OutputTextDelta("hi".to_string()))
            .await
            .is_some()
    );
    assert_eq!(
        state
            .record_ttft_for_response_event(&ResponseEvent::OutputTextDelta("again".to_string()))
            .await,
        None
    );
}

#[tokio::test]
async fn turn_timing_state_records_ttfm_independently_of_ttft() {
    let state = TurnTimingState::default();
    state.mark_turn_started(Instant::now()).await;

    assert!(
        state
            .record_ttft_for_response_event(&ResponseEvent::OutputTextDelta("hi".to_string()))
            .await
            .is_some()
    );
    assert!(
        state
            .record_ttfm_for_turn_item(&TurnItem::AgentMessage(AgentMessageItem {
                file_environment: None,
                moderation: None,
                id: "msg-1".to_string(),
                content: Vec::new(),
                phase: None,
                memory_citation: None,
                delivery: None,
                questions: None,
                content_format: None,
                rendering: None,
            }))
            .await
            .is_some()
    );
    assert_eq!(
        state
            .record_ttfm_for_turn_item(&TurnItem::AgentMessage(AgentMessageItem {
                file_environment: None,
                moderation: None,
                id: "msg-2".to_string(),
                content: Vec::new(),
                phase: None,
                memory_citation: None,
                delivery: None,
                questions: None,
                content_format: None,
                rendering: None,
            }))
            .await,
        None
    );
}

#[tokio::test]
async fn turn_timing_state_records_turn_started_epoch_millis() {
    let state = TurnTimingState::default();
    let before = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system time should be after unix epoch")
        .as_millis();

    let started_at_unix_ms = state.mark_turn_started(Instant::now()).await;

    let after = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system time should be after unix epoch")
        .as_millis();
    assert!(u128::try_from(started_at_unix_ms).is_ok_and(|ms| before <= ms && ms <= after));
    assert_eq!(
        state.started_at_unix_secs().await,
        Some(started_at_unix_ms / 1000)
    );
}

#[tokio::test]
async fn turn_timing_state_tracks_concurrent_items_and_preserves_first_start() {
    let state = TurnTimingState::default();

    state
        .record_item_started("first".to_string(), /*started_at_ms*/ 100)
        .await;
    state
        .record_item_started("second".to_string(), /*started_at_ms*/ 200)
        .await;
    assert_eq!(
        state
            .record_item_started("first".to_string(), /*started_at_ms*/ 300)
            .await,
        100
    );

    assert_eq!(state.take_item_started("second").await, Some(200));
    assert_eq!(state.take_item_started("first").await, Some(100));
}

#[tokio::test]
async fn turn_timing_state_preserves_in_flight_items_after_turn_completion() {
    let state = TurnTimingState::default();
    state
        .record_item_started("first".to_string(), /*started_at_ms*/ 100)
        .await;

    state.mark_turn_started(Instant::now()).await;
    assert_eq!(state.take_item_started("first").await, None);

    state
        .record_item_started("second".to_string(), /*started_at_ms*/ 200)
        .await;
    let _ = state.complete_profile_and_duration_ms().await;
    assert_eq!(state.take_item_started("second").await, Some(200));
}

#[test]
fn response_item_records_turn_ttft_for_first_output_signals() {
    assert!(response_item_records_turn_ttft(
        &ResponseItem::FunctionCall {
            status: None,
            encrypted_content: None,
            id: None,
            name: "shell".to_string(),
            namespace: None,
            arguments: "{}".to_string(),
            call_id: "call-1".to_string(),
            encrypted_function_args: None,
            internal_chat_message_metadata_passthrough: None,
        }
    ));
    assert!(response_item_records_turn_ttft(
        &ResponseItem::CustomToolCall {
            encrypted_content: None,
            id: None,
            status: None,
            call_id: "call-2".to_string(),
            name: "custom".to_string(),
            namespace: None,
            input: "echo hi".to_string(),
            internal_chat_message_metadata_passthrough: None,
        }
    ));
    assert!(response_item_records_turn_ttft(&ResponseItem::Message {
        status: None,
        encrypted_content: None,
        id: None,
        role: "assistant".to_string(),
        content: vec![ContentItem::OutputText {
            annotations: None,
            logprobs: None,
            text: "hello".to_string(),
        }],
        phase: None,
        internal_chat_message_metadata_passthrough: None,
    }));
}

#[test]
fn response_item_records_turn_ttft_ignores_empty_non_output_items() {
    assert!(!response_item_records_turn_ttft(&ResponseItem::Message {
        status: None,
        encrypted_content: None,
        id: None,
        role: "assistant".to_string(),
        content: vec![ContentItem::OutputText {
            annotations: None,
            logprobs: None,
            text: String::new(),
        }],
        phase: None,
        internal_chat_message_metadata_passthrough: None,
    }));
    assert!(!response_item_records_turn_ttft(
        &ResponseItem::FunctionCallOutput {
            id: None,
            call_id: Some("call-1".to_string()),
            name: None,
            namespace: None,
            output: FunctionCallOutputPayload::from_text("ok".to_string()),
            internal_chat_message_metadata_passthrough: None,
        }
    ));
}

#[test]
fn first_sample_takes_total_world_state_wait_per_contributor() {
    let timing = TurnTimingState::default();
    let start = Instant::now();
    let ms = Duration::from_millis;
    timing.profile_state().start(start);
    timing.add_world_state_wait("a", ms(8));
    timing.add_world_state_wait("b", ms(3));
    timing.add_world_state_wait("a", ms(12));

    assert_eq!(
        timing.profile_state().begin_sampling(start + ms(23)),
        Some((true, ms(23), HashMap::from([("a", ms(20)), ("b", ms(3))])))
    );
    timing
        .profile_state()
        .end_phase(start + ms(30), TurnProfilePhase::Sampling);
    timing.add_world_state_wait("a", ms(5));
    assert_eq!(
        timing.profile_state().begin_sampling(start + ms(35)),
        Some((false, ms(5), HashMap::new()))
    );
}

#[test]
fn turn_profile_breaks_down_sampling_blocking_and_retry_overhead() {
    let started_at = Instant::now();
    let mut state = TurnProfileState::default();
    state.start(started_at);

    assert_eq!(
        state.begin_sampling(started_at + Duration::from_millis(100)),
        Some((true, Duration::from_millis(100), HashMap::new()))
    );
    state.end_phase(
        started_at + Duration::from_millis(600),
        TurnProfilePhase::Sampling,
    );
    let _ = state.begin_tool_blocking(started_at + Duration::from_millis(600));
    state.end_phase(
        started_at + Duration::from_millis(900),
        TurnProfilePhase::ToolBlocking,
    );
    state.record_sampling_retry();
    assert_eq!(
        state.begin_sampling(started_at + Duration::from_millis(1_000)),
        Some((false, Duration::from_millis(100), HashMap::new()))
    );
    state.end_phase(
        started_at + Duration::from_millis(1_200),
        TurnProfilePhase::Sampling,
    );

    assert_eq!(
        state.begin_sampling(started_at + Duration::from_millis(1_250)),
        Some((false, Duration::from_millis(50), HashMap::new()))
    );
    state.end_phase(
        started_at + Duration::from_millis(1_300),
        TurnProfilePhase::Sampling,
    );

    assert_eq!(
        state.complete(started_at + Duration::from_millis(1_400)),
        TurnProfile {
            critical_path: codex_analytics::TurnCriticalPath::Disabled,
            before_first_sampling_ms: 100,
            sampling_ms: 750,
            compaction_ms: 0,
            between_sampling_overhead_ms: 150,
            tool_blocking_ms: 300,
            after_last_sampling_ms: 100,
            sampling_request_count: 3,
            sampling_retry_count: 1,
            tools_change_count: 0,
        }
    );
}

#[test]
fn turn_profile_counts_compaction_as_an_exclusive_phase() {
    let started_at = Instant::now();
    let mut state = TurnProfileState {
        path: Some(CriticalPath::default()),
        capture_enabled: true,
        ..Default::default()
    };
    state.start(started_at);

    let _ = state.begin_compaction(started_at + Duration::from_millis(100));
    state.end_phase(
        started_at + Duration::from_millis(300),
        TurnProfilePhase::Compaction,
    );
    assert_eq!(
        state.begin_sampling(started_at + Duration::from_millis(400)),
        Some((true, Duration::from_millis(200), HashMap::new()))
    );
    state.end_phase(
        started_at + Duration::from_millis(700),
        TurnProfilePhase::Sampling,
    );
    let _ = state.begin_compaction(started_at + Duration::from_millis(800));

    assert_eq!(
        state.complete(started_at + Duration::from_millis(1_100)),
        TurnProfile {
            critical_path: codex_analytics::TurnCriticalPath::Complete(
                codex_analytics::TurnCriticalPathDurations {
                    duration_ms: 1100,
                    inference_ms: 800,
                    sampling_ms: 300,
                    sampling_engine_ttft_ms: None,
                    sampling_engine_generation_ms: None,
                    compaction_ms: 500,
                    auto_review_ms: 0,
                    auto_review_overhead_ms: Some(0),
                    user_wait_ms: 0,
                    tools_ms: 0,
                    overhead_ms: 300,
                    unknown_ms: 0,
                }
            ),
            before_first_sampling_ms: 200,
            sampling_ms: 300,
            compaction_ms: 500,
            between_sampling_overhead_ms: 0,
            tool_blocking_ms: 0,
            after_last_sampling_ms: 100,
            sampling_request_count: 1,
            sampling_retry_count: 0,
            tools_change_count: 0,
        }
    );
    let totals = state
        .path
        .as_ref()
        .unwrap()
        .durations(started_at, started_at + Duration::from_millis(1_100));
    assert_eq!(totals.sampling, Duration::from_millis(300));
    assert_eq!(totals.compaction, Duration::from_millis(500));
    assert_eq!(totals.overhead, Duration::from_millis(300));
    assert_eq!(totals.user_wait, Duration::ZERO);
}

#[tokio::test]
async fn turn_profile_and_duration_share_a_completion_instant() {
    let state = TurnTimingState::default();
    state
        .mark_turn_started(Instant::now() - Duration::from_millis(100))
        .await;

    state.enable_critical_path();
    let result = state.complete_profile_and_duration_ms().await;
    assert_eq!(state.complete_profile_and_duration_ms().await, result);
    let (_, duration_ms, profile) = result;
    assert_eq!(
        profile.critical_path,
        codex_analytics::TurnCriticalPath::Complete(codex_analytics::TurnCriticalPathDurations {
            duration_ms: duration_ms.unwrap() as u64,
            inference_ms: 0,
            sampling_ms: 0,
            sampling_engine_ttft_ms: Some(0),
            sampling_engine_generation_ms: Some(0),
            compaction_ms: 0,
            auto_review_ms: 0,
            auto_review_overhead_ms: Some(0),
            user_wait_ms: 0,
            tools_ms: 0,
            overhead_ms: duration_ms.unwrap() as u64,
            unknown_ms: 0,
        })
    );
    let classified_ms = profile.before_first_sampling_ms
        + profile.sampling_ms
        + profile.compaction_ms
        + profile.between_sampling_overhead_ms
        + profile.tool_blocking_ms
        + profile.after_last_sampling_ms;

    assert_eq!(
        duration_ms,
        Some(i64::try_from(classified_ms).expect("profile duration should fit i64"))
    );
}

#[test_case::test_case(100, 50, 50; "wait finishes last")]
#[test_case::test_case(85, 25, 65; "inference finishes last")]
fn yielded_exec_and_wait_join_inference_separately(
    wait_end: u64,
    tools_ms: u64,
    inference_ms: u64,
) {
    let start = Instant::now();
    let at = |ms| start + Duration::from_millis(ms);
    let mut state = TurnProfileState {
        capture_enabled: true,
        path: Some(CriticalPath::default()),
        ..Default::default()
    };
    state.start(start);
    // Exec yields at 35. The cell can run in the background until wait at 75.
    for (sample_start, dispatch, sample_end, tool_end) in [(0, 10, 20, 35), (35, 75, 90, wait_end)]
    {
        state.begin_sampling(at(sample_start));
        let tool =
            state
                .path_at(at(dispatch))
                .unwrap()
                .work(at(dispatch), at(tool_end), WorkKind::Tools);
        state.end_phase(at(sample_end), TurnProfilePhase::Sampling);
        state.begin_tool_blocking(at(sample_end));
        state.tool_dependency = Some(tool);
        state.end_phase(at(sample_end.max(tool_end)), TurnProfilePhase::ToolBlocking);
    }
    let profile = state.complete(at(90.max(wait_end)));
    let totals = profile.critical_path.durations().expect("complete path");
    assert_eq!(
        (totals.tools_ms, totals.inference_ms, totals.duration_ms),
        (tools_ms, inference_ms, tools_ms + inference_ms)
    );
}

#[test]
fn capture_preserves_phases_and_freezes_missing_dependencies() {
    let started_at = Instant::now();
    let time_after_turn_start = |millis| started_at + Duration::from_millis(millis);
    let mut state = TurnProfileState::default();
    state.start(started_at);
    assert!(state.path_at(time_after_turn_start(10)).is_none());
    state.capture_enabled = true;
    state.path = Some(CriticalPath::default());
    assert!(state.begin_sampling(time_after_turn_start(10)).is_some());
    state.end_phase(time_after_turn_start(20), TurnProfilePhase::Sampling);
    assert!(state.begin_tool_blocking(time_after_turn_start(20)));
    state.end_phase(time_after_turn_start(50), TurnProfilePhase::ToolBlocking);
    let profile = state.complete(time_after_turn_start(60));
    assert_eq!(
        state
            .path
            .as_ref()
            .unwrap()
            .durations(started_at, time_after_turn_start(60)),
        PathDurations {
            sampling: Duration::from_millis(10),
            sampling_engine: None,
            unknown: Duration::from_millis(30),
            auto_review_overhead: None,
            overhead: Duration::from_millis(20),
            ..PathDurations::default()
        }
    );
    assert_eq!(
        profile.critical_path,
        codex_analytics::TurnCriticalPath::Complete(codex_analytics::TurnCriticalPathDurations {
            duration_ms: 60,
            inference_ms: 10,
            sampling_ms: 10,
            sampling_engine_ttft_ms: None,
            sampling_engine_generation_ms: None,
            compaction_ms: 0,
            auto_review_ms: 0,
            auto_review_overhead_ms: None,
            user_wait_ms: 0,
            tools_ms: 0,
            overhead_ms: 20,
            unknown_ms: 30,
        })
    );
    let frozen_path = state.path.clone();
    state.end_phase(time_after_turn_start(70), TurnProfilePhase::ToolBlocking);
    assert_eq!(state.complete(time_after_turn_start(80)), profile);
    assert_eq!(state.path, frozen_path);
}

#[tokio::test]
async fn invalidation_and_late_guard_drop_cannot_restore_a_frozen_path() {
    let timing = Arc::new(TurnTimingState::default());
    timing.enable_critical_path();
    timing.invalidate_critical_path(&[UnattributedReview]);
    timing.mark_turn_started(Instant::now()).await;
    let guard = timing.begin_tool_blocking(Some(ToolBatchTiming::default()));
    let barrier = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        for reason in [UnsupportedOperation, UnattributedUserWait] {
            let (timing, barrier) = (&timing, &barrier);
            scope.spawn(move || {
                barrier.wait();
                timing.invalidate_critical_path(&[UnattributedReview, reason]);
            });
        }
    });
    let result = timing.complete_profile_and_duration_ms().await;
    let TurnCriticalPath::Incomplete(reasons) = &result.2.critical_path else {
        panic!("expected incomplete capture");
    };
    assert_eq!(reasons.first(), Some(&UnattributedReview));
    assert_eq!(reasons.len(), 3);
    assert!(reasons.contains(&UnsupportedOperation) && reasons.contains(&UnattributedUserWait));
    timing.invalidate_critical_path(&[ForcedTeardown]);
    timing.enable_critical_path();
    drop(guard);
    assert!(timing.snapshot_path(Instant::now()).is_none());
    assert_eq!(timing.complete_profile_and_duration_ms().await, result);
}

#[test]
fn critical_path_fallback_depends_on_whether_the_turn_started() {
    let now = Instant::now();
    let mut state = TurnProfileState {
        capture_enabled: true,
        ..Default::default()
    };
    assert_eq!(
        state.complete(now).critical_path,
        TurnCriticalPath::Incomplete(vec![MissingTurnStart])
    );
    state.start(now);
    assert_eq!(
        state.complete(now).critical_path,
        TurnCriticalPath::Incomplete(vec![Unclassified])
    );
}

#[tokio::test]
async fn completed_batch_guard_retains_its_path_across_turns() {
    let started_at = Instant::now() - Duration::from_secs(2);
    let previous_turn = TurnTimingState::default();
    let previous_batch = ToolBatchTiming::default();
    let previous_call = previous_turn.direct_tool_timings.start_turn_direct_call(
        "reviewed",
        "turn",
        previous_batch.clone(),
        started_at,
        Some(CriticalPath::default()),
    );
    drop(previous_turn);
    let timing = Arc::new(TurnTimingState::default());
    timing.enable_critical_path();
    timing.mark_turn_started(started_at).await;
    let batch = ToolBatchTiming::default();
    let review_path = CriticalPath::default().work(
        started_at,
        started_at + Duration::from_secs(1),
        WorkKind::AutoReview,
    );
    let call = timing.direct_tool_timings.start_turn_direct_call(
        "reviewed",
        "turn",
        batch.clone(),
        started_at + Duration::from_secs(1),
        Some(review_path),
    );
    // A late guard from an earlier turn cannot finish or invalidate the reused ID.
    drop(previous_call);
    assert!(previous_batch.completed().unwrap().path.is_some());
    assert!(batch.completed().is_none());
    let guard = timing.begin_tool_blocking(Some(batch));
    drop(call);
    drop(guard);
    timing.complete_profile_and_duration_ms().await;
    let path = timing.snapshot_path(Instant::now()).unwrap();
    let totals = path.durations(started_at, path.end().unwrap());
    assert_eq!(totals.auto_review, Duration::from_secs(1));
    assert_eq!(totals.unknown, Duration::ZERO);
    assert!(totals.tools >= Duration::from_secs(1));
}

#[test]
fn critical_path_report_retains_fractional_millisecond_rounding_and_compaction() {
    let start = Instant::now();
    let mut state = TurnProfileState {
        capture_enabled: true,
        path: Some(CriticalPath::default()),
        ..Default::default()
    };
    state.start(start);
    let _ = state.begin_sampling(start);
    let compact_at = start + Duration::from_nanos(999_999);
    state.end_phase(compact_at, TurnProfilePhase::Sampling);
    state.begin_compaction(compact_at);
    let end = start + Duration::from_nanos(1_999_999);
    state.end_phase(end, TurnProfilePhase::Compaction);
    let profile = state.complete(end);
    assert_eq!(
        profile.critical_path,
        codex_analytics::TurnCriticalPath::Complete(codex_analytics::TurnCriticalPathDurations {
            duration_ms: 1,
            inference_ms: 1,
            sampling_ms: 0,
            sampling_engine_ttft_ms: None,
            sampling_engine_generation_ms: None,
            compaction_ms: 1,
            auto_review_ms: 0,
            auto_review_overhead_ms: Some(0),
            user_wait_ms: 0,
            tools_ms: 0,
            overhead_ms: 0,
            unknown_ms: 0,
        })
    );
}

#[test_case::test_case(false; "child_capture_disabled")]
#[test_case::test_case(true; "child_capture_enabled")]
#[tokio::test]
async fn review_execution_uses_frozen_profile_window(capture_enabled: bool) {
    let timing = super::TurnTimingState::default();
    let execution = codex_direct_tool_timing::ReviewExecution::default();
    execution.observe();
    timing.observe_review_execution(execution.clone()).await;
    if capture_enabled {
        timing.enable_critical_path();
    }
    let start = Instant::now() - Duration::from_millis(25);
    timing.mark_turn_started(start).await;
    let first = timing.complete_profile_and_duration_ms().await;
    let end = timing.state.lock().await.completed_at.unwrap().0;
    assert_eq!(timing.complete_profile_and_duration_ms().await, first);
    execution.seal();
    let review_start = start - Duration::from_millis(100);
    let review_end = end + Duration::from_millis(200);
    let path = CriticalPath::default().auto_review(review_start, review_end, vec![execution]);
    let totals = path.durations(review_start, review_end);
    assert_eq!(
        totals.auto_review_overhead,
        Some(Duration::from_millis(300))
    );
    assert_eq!(totals.auto_review, review_end.duration_since(review_start));
    assert_eq!(first.1, Some(end.duration_since(start).as_millis() as i64));
}

#[tokio::test]
async fn sampling_guard_maps_optional_engine_timing_and_freezes_profile() {
    let durations = |(ttft, generation)| codex_api::ResponseEngineDurations {
        ttft: Duration::from_millis(ttft),
        generation: Duration::from_millis(generation),
    };
    for (first_measurement, last_measurement, expected) in [
        (None, None, (None, None)),
        (None, Some((0, 0)), (Some(0), Some(0))),
        (None, Some((17, 31)), (Some(17), Some(31))),
        (Some((11, 22)), Some((17, 31)), (None, None)),
    ] {
        let timing = Arc::new(TurnTimingState::default());
        let start = Instant::now() - Duration::from_secs(1);
        timing.mark_turn_started(start).await;
        timing.enable_critical_path();
        assert!(timing.profile_state().begin_sampling(start).is_some());
        let mut guard = super::TurnProfileTimingGuard {
            timing: Arc::clone(&timing),
            phase: TurnProfilePhase::Sampling,
            active: true,
            tool_batch: None,
            engine_timing: None,
            resampled: false,
        };
        if let Some(first_measurement) = first_measurement {
            guard.set_engine_timing(Some(durations(first_measurement)));
            guard.mark_resampled();
        }
        guard.set_engine_timing(last_measurement.map(durations));
        drop(guard);
        let end = Instant::now();
        let profile = timing.profile_state().complete(end);
        let codex_analytics::TurnCriticalPath::Complete(path) = &profile.critical_path else {
            panic!("expected complete sampling path");
        };
        assert_eq!(
            (
                path.sampling_engine_ttft_ms,
                path.sampling_engine_generation_ms
            ),
            expected,
        );
        assert_eq!(
            timing
                .profile_state()
                .complete(end + Duration::from_secs(1)),
            profile
        );
    }
}
