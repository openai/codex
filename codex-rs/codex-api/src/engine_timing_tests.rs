#![cfg(test)]

use super::*;
use codex_protocol::protocol::InferenceTimingBoundary;
use pretty_assertions::assert_eq;
use serde_json::json;

fn completed_path(total_ms: f64, generation_ms: f64) -> Value {
    json!({
        "scope": "response",
        "num_engine_calls": 1,
        "engine_iapi_total_ms": total_ms,
        "sampling_and_stream_total_ms": generation_ms,
    })
}

#[test]
fn accepts_response_scoped_single_call_and_preserves_zero() {
    let value = json!({
        "response_id": "resp-1",
        "critical_path": completed_path(/*total_ms*/ 7690.0, /*generation_ms*/ 6757.0),
    });
    assert_eq!(
        parse(&value),
        Some(ResponseEngineTiming {
            response_id: "resp-1".into(),
            completed: Some(ResponseEngineDurations {
                ttft: Duration::from_millis(933),
                generation: Duration::from_millis(6757),
            }),
            pre_visible: None,
        })
    );
    let mut zero = value;
    zero["critical_path"]["sampling_and_stream_total_ms"] = json!(0);
    zero["critical_path"]["engine_iapi_total_ms"] = json!(0);
    assert_eq!(
        parse(&zero).unwrap().completed,
        Some(ResponseEngineDurations {
            ttft: Duration::ZERO,
            generation: Duration::ZERO,
        })
    );
}

#[test]
fn rejects_incomplete_cumulative_multiple_and_invalid_measurements() {
    let valid = json!({"response_id":"resp-1", "critical_path": {
        "scope":"response", "num_engine_calls":1,
        "engine_iapi_total_ms":100, "sampling_and_stream_total_ms":70
    }});
    for (key, value) in [
        ("scope", json!("logical_turn")),
        ("num_engine_calls", json!(2)),
        ("engine_iapi_total_ms", json!(null)),
        ("engine_iapi_total_ms", json!(-1)),
        ("sampling_and_stream_total_ms", json!(101)),
        ("sampling_and_stream_total_ms", json!("70")),
        ("sampling_and_stream_total_ms", json!(null)),
        ("sampling_and_stream_total_ms", json!(-1)),
        ("engine_iapi_total_ms", json!(1e300)),
        ("num_engine_calls", json!(0)),
    ] {
        let mut input = valid.clone();
        input["critical_path"][key] = value;
        assert!(parse(&input).is_none(), "accepted {input}");
    }
}

#[test]
fn timing_sideband_without_a_harness_boundary_preserves_both_scopes() {
    let mut critical_path = completed_path(/*total_ms*/ 80.0, /*generation_ms*/ 60.0);
    critical_path["coverage"] = json!("missing_harness_boundary");
    let event: crate::sse::responses::ResponsesStreamEvent = serde_json::from_value(json!({
        "type": "responsesapi.websocket_timing",
        "timing_metrics": {
            "response_id": "resp-1",
            "critical_path": critical_path,
            "pre_visible_inference": pre_visible_summary(),
        }
    }))
    .unwrap();
    let mut tracker = ResponseEngineTimingTracker::default();
    tracker.record_response();
    tracker.record_timing(event.engine_timing().expect("timing sideband"));
    assert_eq!(
        tracker.take_for_response("resp-1"),
        Some(ResponseEngineTiming {
            response_id: "resp-1".into(),
            completed: Some(ResponseEngineDurations {
                ttft: Duration::from_millis(20),
                generation: Duration::from_millis(60),
            }),
            pre_visible: Some(expected_pre_visible_timing()),
        })
    );
}

#[test]
fn correlates_only_one_created_response_and_matching_measurement() {
    let timing = ResponseEngineTiming {
        response_id: "resp-1".to_owned(),
        completed: Some(ResponseEngineDurations {
            ttft: Duration::from_millis(17),
            generation: Duration::from_millis(31),
        }),
        pre_visible: None,
    };
    for (responses, measurements, completed_id, expected) in [
        (1, 1, "resp-1", Some(timing.clone())),
        (0, 1, "resp-1", None),
        (1, 0, "resp-1", None),
        (2, 1, "resp-1", None),
        (1, 2, "resp-1", None),
        (1, 1, "resp-2", None),
    ] {
        let mut tracker = ResponseEngineTimingTracker::default();
        for _ in 0..responses {
            tracker.record_response();
        }
        for _ in 0..measurements {
            tracker.record_timing(timing.clone());
        }
        assert_eq!(tracker.take_for_response(completed_id), expected);
        assert_eq!(tracker.take_for_response(completed_id), None);
    }
}

fn pre_visible_summary() -> Value {
    json!({"version": 1, "complete": true, "boundary": "first_output_text_or_refusal",
        "num_engine_calls": 1, "engine_service_ttft_ms": 100.0,
        "engine_service_sampling_ms": 700.0})
}

fn expected_pre_visible_timing() -> EngineTiming {
    EngineTiming {
        version: 1,
        complete: true,
        boundary: InferenceTimingBoundary::FirstOutputTextOrRefusal,
        num_engine_calls: 1,
        engine_service_ttft_ms: Some(100.0),
        engine_service_sampling_ms: Some(700.0),
    }
}

#[test]
fn timing_scopes_are_validated_independently() {
    let completed = completed_path(/*total_ms*/ 1000.0, /*generation_ms*/ 900.0);
    let pre_visible = pre_visible_summary();
    let mut multiple_calls = pre_visible.clone();
    multiple_calls["num_engine_calls"] = json!(2);
    for (complete_path, summary, has_completed, expected_pre_visible_calls) in [
        (completed.clone(), Value::Null, true, None),
        (Value::Null, pre_visible.clone(), false, Some(1)),
        (
            completed_path(/*total_ms*/ 20.0, /*generation_ms*/ 80.0),
            pre_visible.clone(),
            false,
            Some(1),
        ),
        (completed.clone(), pre_visible, true, Some(1)),
        (
            json!({"scope":"response", "num_engine_calls":2}),
            multiple_calls,
            false,
            Some(2),
        ),
        (completed, json!({"version":2}), true, None),
    ] {
        let input = json!({
            "response_id": "resp-1",
            "critical_path": complete_path,
            "pre_visible_inference": summary,
        });
        assert_eq!(
            parse(&input),
            Some(ResponseEngineTiming {
                response_id: "resp-1".into(),
                completed: has_completed.then_some(ResponseEngineDurations {
                    ttft: Duration::from_millis(100),
                    generation: Duration::from_millis(900),
                }),
                pre_visible: expected_pre_visible_calls.map(|num_engine_calls| EngineTiming {
                    num_engine_calls,
                    ..expected_pre_visible_timing()
                }),
            }),
            "unexpected timing for {input}",
        );
    }
}

#[test]
fn correlates_separate_timing_scopes_independently() {
    let completed = parse(&json!({"response_id":"resp-1", "critical_path": {
        "scope":"response", "num_engine_calls":1,
        "engine_iapi_total_ms":1000, "sampling_and_stream_total_ms":900
    }}))
    .unwrap();
    let pre_visible =
        parse(&json!({"response_id":"resp-1", "pre_visible_inference":pre_visible_summary()}))
            .unwrap();
    let both = ResponseEngineTiming {
        pre_visible: pre_visible.pre_visible.clone(),
        ..completed.clone()
    };
    let mismatched = ResponseEngineTiming {
        response_id: "resp-2".into(),
        ..pre_visible.clone()
    };
    for (events, expected) in [
        (vec![pre_visible.clone(), completed.clone()], both.clone()),
        (vec![completed.clone(), pre_visible.clone()], both),
        (vec![pre_visible.clone()], pre_visible.clone()),
        (vec![completed.clone(), mismatched], completed.clone()),
        (
            vec![completed.clone(), pre_visible.clone(), pre_visible],
            completed,
        ),
    ] {
        let mut tracker = ResponseEngineTimingTracker::default();
        tracker.record_response();
        for event in events {
            tracker.record_timing(event);
        }
        assert_eq!(tracker.take_for_response("resp-1"), Some(expected));
    }
}

#[test]
fn rejects_invalid_pre_visible_timing_or_response_id() {
    for (key, value) in [
        ("version", json!(2)),
        ("boundary", json!("unknown")),
        ("num_engine_calls", json!(0)),
        ("engine_service_ttft_ms", json!(-1)),
        ("engine_service_sampling_ms", Value::Null),
    ] {
        let mut summary = pre_visible_summary();
        summary[key] = value;
        assert_eq!(
            parse(&json!({"response_id":"resp-1", "pre_visible_inference":summary})),
            None
        );
    }
    for id in [Value::Null, json!("")] {
        assert_eq!(
            parse(&json!({"response_id":id, "pre_visible_inference":pre_visible_summary()})),
            None
        );
    }
}

#[test]
fn preserves_incomplete_pre_visible_response_end_coverage() {
    let mut summary = pre_visible_summary();
    summary["boundary"] = json!("response_end");
    summary["complete"] = json!(false);
    summary["engine_service_ttft_ms"] = Value::Null;
    assert_eq!(
        parse(&json!({"response_id":"resp-1", "pre_visible_inference":summary})),
        Some(ResponseEngineTiming {
            response_id: "resp-1".into(),
            completed: None,
            pre_visible: Some(EngineTiming {
                complete: false,
                boundary: InferenceTimingBoundary::ResponseEnd,
                engine_service_ttft_ms: None,
                ..expected_pre_visible_timing()
            }),
        })
    );
}
