//! Regression coverage for retry advice carried by failed Responses events.

use super::process_responses_event;
use super::spawn_response_stream;
use crate::api_bridge::map_api_error;
use crate::common::ResponseEvent;
use bytes::Bytes;
use codex_client::StreamResponse;
use codex_http_client::RetryAfter;
use codex_protocol::error::AudioInputErrorKind;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::error::CyberFallbackPolicy;
use codex_protocol::error::CyberPolicyContext;
use codex_protocol::error::SpendLimitScope;
use codex_protocol::protocol::CodexErrorInfo;
use codex_protocol::turn_input::CyberAccessProgram;
use futures::StreamExt;
use futures::stream;
use http::HeaderMap;
use http::StatusCode;
use pretty_assertions::assert_eq;
use serde_json::json;
use std::time::Duration;

fn cyber_context(error: crate::error::ApiError) -> CyberPolicyContext {
    let error = map_api_error(error);
    assert_eq!(error.retry_delay(/*retry_count*/ 1), None);
    let CodexErrorDetails::CyberPolicy { context, .. } = error.details() else {
        panic!("expected cyber policy, got {error:?}");
    };
    context.as_ref().clone()
}

fn stream_cyber_context(event: serde_json::Value) -> CyberPolicyContext {
    let event = serde_json::from_value(event).unwrap();
    cyber_context(process_responses_event(event).unwrap_err().into_api_error())
}

#[test]
fn cyber_fallback_requires_an_exact_provider_hint_across_transports() {
    for (hint, expected) in [
        (json!({}), None),
        (json!({"codex_cyber_fallback":"future"}), None),
        (
            json!({"codex_cyber_fallback":"daybreak_blue_v1","daybreak_recovery":{}}),
            None,
        ),
        (
            json!({"codex_cyber_fallback":"daybreak_blue_v1"}),
            Some(CyberFallbackPolicy::DaybreakBlueV1),
        ),
    ] {
        let mut error = hint;
        error["code"] = json!("cyber_policy");
        error["message"] = json!("daybreak_blue_v1");
        let http = cyber_context(crate::error::ApiError::Transport(
            crate::TransportError::Http {
                status: StatusCode::BAD_REQUEST,
                url: None,
                headers: None,
                body: Some(json!({"error":error}).to_string()),
                retry_after: None,
            },
        ));
        let standalone = stream_cyber_context(json!({"type":"error","error":error}));
        let failed = stream_cyber_context(json!({
            "type":"response.failed",
            "response":{"id":"resp-a","status":"failed","error":error,"access_programs":null,"output":[],
                "usage":{"input_tokens":8,"output_tokens":1,"total_tokens":9}}
        }));
        assert_eq!(http.fallback, expected);
        assert_eq!(standalone, http);
        assert_eq!(failed.fallback, expected);
        assert_eq!(failed.response_id.as_deref(), Some("resp-a"));
        assert_eq!(failed.resolved_program, Some(CyberAccessProgram::Standard));
        assert_eq!(failed.token_usage.unwrap().total_tokens, 9);
    }
}

#[test]
fn cyber_fallback_rejects_ambiguous_or_partially_executed_failures() {
    for mut response in [
        json!({"status":"failed","access_programs":null,"output":[]}),
        json!({"id":"resp-a","access_programs":null,"output":[]}),
        json!({"id":"resp-a","status":"failed","access_programs":null}),
        json!({"id":"resp-a","status":"failed","output":[]}),
        json!({"id":"resp-a","status":"failed","access_programs":{},"output":[]}),
        json!({"id":"resp-a","status":"failed","access_programs":{"cyber":"daybreak_blue"},"output":[]}),
        json!({"id":"resp-a","status":"failed","access_programs":null,"output":[{"type":"function_call"}]}),
        json!({"id":"resp-a","status":"failed","access_programs":null,"output":[],"daybreak_recovery":{}}),
    ] {
        response["error"] =
            json!({"code":"cyber_policy","codex_cyber_fallback":"daybreak_blue_v1"});
        let failed = stream_cyber_context(json!({"type":"response.failed","response":response}));
        assert_eq!(failed.fallback, None);
    }
}

#[tokio::test(start_paused = true)]
async fn cyber_fallback_requires_the_matching_terminal_and_accounts_for_its_usage_once() {
    let error = json!({"code":"cyber_policy","codex_cyber_fallback":"daybreak_blue_v1"});
    let first = json!({"type":"error","response_id":"a","error":error});
    let failed = json!({"type":"response.failed","response":{
        "id":"a","status":"failed","access_programs":null,"output":[],"error":error,
        "usage":{"input_tokens":18,"output_tokens":0,"total_tokens":18}
    }});
    let expected = stream_cyber_context(failed.clone());
    assert_eq!(expected.fallback, Some(CyberFallbackPolicy::DaybreakBlueV1));
    assert_eq!(expected.token_usage.as_ref().unwrap().total_tokens, 18);
    let created = json!({"type":"response.created","response":{"id":"a","access_programs":null}});
    let timing =
        json!({"type":"responsesapi.websocket_timing","timing_metrics":{"response_id":"a"}});
    let progress = json!({"type":"response.in_progress","response":{
        "id":"a","access_programs":{"cyber":"standard"},"output":[]
    }});
    for events in [
        vec![
            created.clone(),
            progress.clone(),
            first.clone(),
            failed.clone(),
        ],
        vec![progress.clone(), first.clone(), failed.clone()],
        vec![first.clone(), timing, failed.clone()],
        vec![json!({"type":"error","error":error}), failed.clone()],
    ] {
        let result = keep_open_stream_error(events).await;
        assert_eq!(cyber_context(result), expected);
    }

    let foreign = json!({"type":"response.created","response":{"id":"b","access_programs":null}});
    for events in [
        vec![foreign.clone(), first.clone(), failed.clone()],
        vec![foreign.clone(), failed.clone()],
        vec![foreign, progress, first.clone(), failed.clone()],
        vec![
            json!({"type":"response.in_progress","response":{"id":"b","access_programs":null}}),
            first.clone(),
            failed.clone(),
        ],
        vec![
            created,
            json!({"type":"error","error":error,"response":null}),
            failed.clone(),
        ],
    ] {
        let context = cyber_context(keep_open_stream_error(events).await);
        assert_eq!(context.fallback, None);
        assert_eq!(context.token_usage, None);
        assert_eq!(context.resolved_program, None);
    }

    let mut original = first.clone();
    original["error"]["message"] = json!("original refusal");
    for (field, conflict) in [
        ("id", json!("other")),
        ("status", json!("completed")),
        ("access_programs", json!({"cyber":"daybreak_blue"})),
        ("output", json!([{"type":"function_call"}])),
        ("error", json!({"code":"cyber_policy"})),
    ] {
        let mut terminal = failed.clone();
        terminal["response"][field] = conflict;
        let result = keep_open_stream_error(vec![original.clone(), terminal]).await;
        if matches!(field, "id" | "status") {
            assert!(
                matches!(&result, crate::ApiError::CyberPolicy { message, .. } if message == "original refusal")
            );
        }
        let context = cyber_context(result);
        assert_eq!(context.fallback, None, "{field}");
        if matches!(field, "id" | "status") {
            assert_eq!(context.token_usage, None);
            assert_eq!(context.resolved_program, None);
        }
    }

    for output in [
        json!({"type":"response.in_progress","response":{"id":"a","access_programs":{"cyber":"daybreak_blue"}}}),
        json!({"type":"response.function_call_arguments.delta","delta":"{"}),
        json!({"type":"response.output_text.delta","delta":17}),
        json!({"type":"response.output_item.added","item":{}}),
        json!({"type":"response.future_action.done"}),
    ] {
        let result = keep_open_stream_error(vec![output, first.clone(), failed.clone()]).await;
        let mut withheld = expected.clone();
        withheld.fallback = None;
        assert_eq!(cyber_context(result), withheld);
    }

    let start = tokio::time::Instant::now();
    let result = keep_open_stream_error(vec![first]).await;
    assert_eq!(cyber_context(result).fallback, None);
    let elapsed = start.elapsed();
    let window = Duration::from_secs(3);
    // Tokio may round the deadline up by one timer tick.
    assert!(
        (window..=window + Duration::from_millis(1)).contains(&elapsed),
        "{elapsed:?}"
    );
}

#[test]
fn cyber_fallback_distinguishes_resolved_access_from_unknown_access() {
    for (response, expected) in [
        (json!({}), None),
        (
            json!({"access_programs":null}),
            Some(CyberAccessProgram::Standard),
        ),
        (
            json!({"access_programs":{"cyber":"daybreak_blue"}}),
            Some(CyberAccessProgram::DaybreakBlue),
        ),
    ] {
        let event =
            serde_json::from_value(json!({"type":"response.created","response":response})).unwrap();
        let Some(ResponseEvent::Created {
            cyber_access_program,
            ..
        }) = process_responses_event(event).unwrap()
        else {
            panic!("expected response.created");
        };
        assert_eq!(cyber_access_program, expected);
    }
}

#[test]
fn audio_validation_codes_map_to_non_retryable_audio_input_errors_on_all_transports() {
    use AudioInputErrorKind::*;
    let combined = "The combined audio input is too large.";
    for (code, message, expected) in [
        ("audio_too_large", combined, CombinedTooLarge),
        (
            "audio_too_large",
            "The audio input is too long.",
            RecordingTooLong,
        ),
        (
            "audio_too_large",
            "The audio input is too large.",
            Recording,
        ),
        (
            "audio_too_large",
            "Audio duration 1260.01 exceeds maximum duration of 1200.0.",
            RecordingTooLong,
        ),
        (
            "audio_too_large",
            "Audio must be less than 100.0 MB in size.",
            Recording,
        ),
        (
            "audio_too_large",
            "Audio duration unknown exceeds maximum duration of 1200.0.",
            UnknownSizeLimit,
        ),
        (
            "audio_too_large",
            "The combined audio input is too large. Retry later.",
            UnknownSizeLimit,
        ),
        ("audio_too_large", "Invalid recording.", UnknownSizeLimit),
        ("invalid_audio", combined, Recording),
        ("audio_too_short", "Invalid recording.", Recording),
        ("invalid_audio", "Invalid recording.", Recording),
        ("invalid_audio_data", "Invalid recording.", Recording),
        ("invalid_audio_format", "Invalid recording.", Recording),
        ("missing_audio_sample_rate", "Invalid recording.", Recording),
    ] {
        let detail = json!({"code": code, "message": message, "param": "input"});
        let http_error = map_api_error(crate::error::ApiError::Transport(
            crate::TransportError::Http {
                status: StatusCode::BAD_REQUEST,
                url: None,
                headers: None,
                body: Some(json!({"error": detail}).to_string()),
                retry_after: None,
            },
        ));
        let mut errors = vec![http_error];
        for failure in [
            json!({"type": "error", "error": detail}),
            json!({"type": "response.failed", "response": {"error": detail}}),
        ] {
            let event = serde_json::from_value(failure).unwrap();
            errors.push(map_api_error(
                process_responses_event(event).unwrap_err().into_api_error(),
            ));
        }
        for error in errors {
            assert_eq!(error.retry_delay(/*retry_count*/ 1), None);
            assert!(
                matches!(
                    error.details(),
                    codex_protocol::error::CodexErrorDetails::InvalidAudioInput { kind, .. } if *kind == expected
                ),
                "{code} / {message}: {error:?}"
            );
            assert_eq!(error.to_string(), message);
        }
    }
}

/// Only the explicit policy capacity code changes overload attribution.
#[tokio::test(start_paused = true)]
async fn policy_capacity_classification_preserves_overload_retry_behavior() {
    for (code, error_type, expected) in [
        (
            "policy_capacity_unavailable",
            None,
            CodexErrorInfo::PolicyCapacityUnavailable,
        ),
        (
            "server_is_overloaded",
            Some("policy_error"),
            CodexErrorInfo::ServerOverloaded,
        ),
        (
            "server_is_overloaded",
            None,
            CodexErrorInfo::ServerOverloaded,
        ),
    ] {
        for retry_after in [Some("3"), None] {
            let event = serde_json::from_value(json!({
                "type": "response.failed",
                "response": {"error": {
                    "type": error_type,
                    "code": code,
                    "headers": {"Retry-After": retry_after},
                }},
            }))
            .unwrap();
            let error = map_api_error(process_responses_event(event).unwrap_err().into_api_error());
            assert_eq!(
                (
                    error.to_codex_protocol_error(),
                    error.retry_delay(/*retry_count*/ 1),
                    error.to_string()
                ),
                (
                    expected.clone(),
                    retry_after.map(|_| Duration::from_secs(3)),
                    if expected == CodexErrorInfo::PolicyCapacityUnavailable {
                        "Policy-restricted capacity is unavailable. Please try again later."
                    } else {
                        "Selected model is at capacity. Please try a different model."
                    }
                    .to_string()
                )
            );
        }
    }
}

/// Terminal provider failures ignore retry headers and stop before a later completed event.
#[tokio::test(start_paused = true)]
async fn terminal_failure_with_retry_header_ends_stream_immediately() {
    for (code, expected) in [
        ("flex_unavailable", CodexErrorInfo::FlexUnavailable),
        ("budget_reached", CodexErrorInfo::SessionBudgetExceeded),
        (
            "api_key_spend_limit_exceeded",
            CodexErrorInfo::ApiKeySpendLimitExceeded,
        ),
        (
            "project_spend_limit_exceeded",
            CodexErrorInfo::ProjectSpendLimitExceeded,
        ),
        (
            "organization_spend_limit_exceeded",
            CodexErrorInfo::OrganizationSpendLimitExceeded,
        ),
        ("inference_hook_denied", CodexErrorInfo::InferenceHookDenied),
        (
            "context_length_exceeded",
            CodexErrorInfo::ContextWindowExceeded,
        ),
        ("invalid_access_program", CodexErrorInfo::Other),
        ("unsupported_access_program", CodexErrorInfo::Other),
        ("content_policy_violation", CodexErrorInfo::InvalidPrompt),
        (
            "access_program_not_enabled",
            CodexErrorInfo::HttpConnectionFailed {
                http_status_code: None,
            },
        ),
    ] {
        let error = json!({
            "code": code,
            "plan_type": 42,
            "headers": {"retry-after": "300"}
        });
        for failure in [
            json!({"type": "error", "error": error}),
            json!({"type": "response.failed", "response": {"error": error}}),
        ] {
            let completed = json!({"type": "response.completed", "response": {"id": "later"}});
            let bytes = stream::iter([Ok(Bytes::from(format!(
                "data: {failure}\n\ndata: {completed}\n\n"
            )))])
            .chain(stream::pending());
            let mut stream = spawn_response_stream(
                StreamResponse {
                    status: StatusCode::OK,
                    headers: HeaderMap::new(),
                    bytes: Box::pin(bytes),
                },
                Duration::from_secs(60),
                /*telemetry*/ None,
                /*turn_state*/ None,
            );
            let error = loop {
                match stream.next().await {
                    Some(Ok(ResponseEvent::RateLimits(_))) => {}
                    Some(Err(error)) => break map_api_error(error),
                    event => panic!("expected a terminal error for {code}, got {event:?}"),
                }
            };
            assert_eq!(
                (
                    error.to_codex_protocol_error(),
                    error.retry_delay(/*retry_count*/ 1)
                ),
                (expected.clone(), None)
            );
            assert!(stream.next().await.is_none());
        }
    }
}

#[test]
fn statusless_model_errors_have_no_http_status() {
    let error = json!({"code": "model_not_found"});
    for event in [
        json!({"type": "error", "error": error}),
        json!({"type": "response.failed", "response": {"error": error}}),
    ] {
        let event = serde_json::from_value(event).unwrap();
        let error = map_api_error(process_responses_event(event).unwrap_err().into_api_error());
        assert_eq!(
            (
                error.to_codex_protocol_error(),
                error.http_status_code_value()
            ),
            (CodexErrorInfo::ModelNotFound, None)
        );
    }
}

/// Error headers beat rate-limit message advice; invalid ones fall back.
#[tokio::test(start_paused = true)]
async fn rate_limit_plaintext_loses_to_valid_error_header() {
    for code in ["rate_limit_exceeded", "slow_down"] {
        for (error_header, expected_seconds) in [
            (Some("2"), 2),
            (Some("0"), 0),
            (Some("Wed, 21 Oct 2015 07:28:00 GMT"), 0),
            (Some("bad"), 35),
            (None, 35),
        ] {
            let event = serde_json::from_value(json!({
                "type": "response.failed",
                "response": {
                    "error": {
                        "code": code,
                        "message": "Try again in 35 seconds.",
                        "headers": {"Retry-After": error_header}
                    }
                }
            }))
            .unwrap();
            let error = map_api_error(process_responses_event(event).unwrap_err().into_api_error());
            assert_eq!(
                error.retry_after(),
                RetryAfter::from_delay(Duration::from_secs(expected_seconds))
            );
        }
    }
}

/// Retry advice uses the same HTTP value validation as other event headers.
#[tokio::test(start_paused = true)]
async fn streamed_retry_after_uses_http_header_validation() {
    for (error_headers, expected_seconds) in [
        (json!({"retry-after": "\n5\n"}), 12),
        (json!({"retry-after": "\t5\t"}), 5),
        (json!({"Retry-After": "5", "retry-after": "30"}), 30),
    ] {
        let event = serde_json::from_value(json!({
            "type": "response.failed",
            "response": {"error": {"code": "rate_limit_exceeded", "message": "Try again in 12 seconds.", "headers": error_headers}}
        }))
        .unwrap();
        let error = map_api_error(process_responses_event(event).unwrap_err().into_api_error());
        assert_eq!(
            error.retry_after(),
            RetryAfter::from_delay(Duration::from_secs(expected_seconds))
        );
    }
}

/// Event headers retain their deadlines for overload and generic failures.
#[tokio::test(start_paused = true)]
async fn retry_header_survives_other_failed_responses() {
    for (code, expected_code) in [
        ("server_is_overloaded", CodexErrorInfo::ServerOverloaded),
        ("safety_violation", CodexErrorInfo::Other),
        ("unknown_failure", CodexErrorInfo::Other),
    ] {
        let event = serde_json::from_value(json!({
            "type": "response.failed",
            "response": {"error": {"code": code, "headers": {"retry-after": "7"}}},
        }))
        .unwrap();
        let error = map_api_error(process_responses_event(event).unwrap_err().into_api_error());
        assert_eq!(
            (
                error.to_codex_protocol_error(),
                error.retry_after(),
                error.retry_delay(/*retry_count*/ 1),
            ),
            (
                expected_code,
                RetryAfter::from_delay(Duration::from_secs(7)),
                Some(Duration::from_secs(7)),
            )
        );
    }
}

/// An event header cannot make a quota or policy failure retryable.
#[tokio::test(start_paused = true)]
async fn retry_header_does_not_override_terminal_errors() {
    for code in ["insufficient_quota", "cyber_policy", "bio_policy"] {
        let event = serde_json::from_value(json!({
            "type": "response.failed",
            "response": {"error": {"code": code, "headers": {"retry-after": "1"}}}
        }))
        .unwrap();
        let error = map_api_error(process_responses_event(event).unwrap_err().into_api_error());
        assert_eq!(error.retry_delay(/*retry_count*/ 1), None, "{code}");
    }
}

/// Exercise the SSE delivery path while the provider leaves its connection open.
async fn keep_open_error(event: serde_json::Value) -> crate::ApiError {
    let started = tokio::time::Instant::now();
    let error = keep_open_stream_error(vec![event]).await;
    assert_eq!(started.elapsed(), Duration::ZERO);
    error
}

async fn keep_open_stream_error(events: Vec<serde_json::Value>) -> crate::ApiError {
    let bytes = stream::iter(
        events
            .into_iter()
            .map(|event| Ok(Bytes::from(format!("data: {event}\n\n")))),
    )
    .chain(stream::pending());
    let mut response = spawn_response_stream(
        StreamResponse {
            status: StatusCode::OK,
            headers: HeaderMap::new(),
            bytes: Box::pin(bytes),
        },
        Duration::from_secs(60),
        /*telemetry*/ None,
        /*turn_state*/ None,
    );
    let error = loop {
        match response.next().await {
            Some(Ok(ResponseEvent::RateLimits(_) | ResponseEvent::Created { .. })) => {}
            Some(Err(error)) => break error,
            other => panic!("expected an error, got {other:?}"),
        }
    };
    assert!(response.next().await.is_none());
    error
}

fn error_forms(detail: serde_json::Value) -> [serde_json::Value; 2] {
    [
        json!({"type": "error", "error": detail}),
        json!({"type": "response.failed", "response": {"error": detail}}),
    ]
}

#[tokio::test(start_paused = true)]
async fn strong_session_required_ends_the_stream_with_sign_in_guidance() {
    for (message, expected) in [
        ("Use your workspace SSO.", "Use your workspace SSO."),
        (
            " ",
            "Sign in again with a passkey or SSO, then reconnect the app and retry.",
        ),
    ] {
        for event in error_forms(json!({
            "code": "daybreak_red_strong_session_required",
            "message": message,
            "headers": {"retry-after": "300"}
        })) {
            let error = map_api_error(keep_open_error(event).await);
            assert_eq!(error.to_string(), expected);
            assert_eq!(error.to_codex_protocol_error(), CodexErrorInfo::Other);
            assert_eq!(error.retry_delay(/*retry_count*/ 1), None);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn terminal_codes_exit_keep_open_sse_in_both_event_forms() {
    use crate::ApiError;
    for code in [
        "audio_too_large",
        "audio_too_short",
        "invalid_audio",
        "invalid_audio_data",
        "invalid_audio_format",
        "missing_audio_sample_rate",
        "model_not_found",
        "insufficient_quota",
        "credit_balance_exhausted",
        "api_key_spend_limit_exceeded",
        "organization_spend_limit_exceeded",
        "project_spend_limit_exceeded",
        "usage_not_included",
        "invalid_prompt",
        "misalignment_policy_violation",
    ] {
        for event in error_forms(
            json!({"code": code, "message": "Rejected.", "headers": {"Retry-After": "7"}}),
        ) {
            let error = keep_open_error(event).await;
            match (code, &error) {
                (
                    "audio_too_large",
                    ApiError::InvalidAudioInput {
                        kind: AudioInputErrorKind::UnknownSizeLimit,
                        ..
                    },
                )
                | (
                    "audio_too_short"
                    | "invalid_audio"
                    | "invalid_audio_data"
                    | "invalid_audio_format"
                    | "missing_audio_sample_rate",
                    ApiError::InvalidAudioInput {
                        kind: AudioInputErrorKind::Recording,
                        ..
                    },
                )
                | ("model_not_found", ApiError::ModelNotFound { status: None, .. })
                | ("insufficient_quota" | "credit_balance_exhausted", ApiError::QuotaExceeded)
                | (
                    "api_key_spend_limit_exceeded",
                    ApiError::SpendLimitExceeded(SpendLimitScope::ApiKey),
                )
                | (
                    "project_spend_limit_exceeded",
                    ApiError::SpendLimitExceeded(SpendLimitScope::Project),
                )
                | (
                    "organization_spend_limit_exceeded",
                    ApiError::SpendLimitExceeded(SpendLimitScope::Organization),
                )
                | ("usage_not_included", ApiError::UsageNotIncluded)
                | ("invalid_prompt", ApiError::InvalidPrompt { .. })
                | ("misalignment_policy_violation", ApiError::MisalignmentPolicyViolation { .. }) =>
                    {}
                _ => panic!("wrong error for {code}: {error:?}"),
            }
            let error = map_api_error(error);
            assert_eq!(error.retry_delay(/*retry_count*/ 1), None, "{code}");
            assert!(!error.requires_http_fallback(), "{code}");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn overload_advice_survives_keep_open_sse_in_both_event_forms() {
    for (code, expected) in [
        ("server_is_overloaded", CodexErrorInfo::ServerOverloaded),
        (
            "policy_capacity_unavailable",
            CodexErrorInfo::PolicyCapacityUnavailable,
        ),
    ] {
        for (header, delay) in [
            (Some("7"), Some(Duration::from_secs(7))),
            (Some("bad"), None),
            (None, None),
        ] {
            let mut detail = json!({"code": code});
            if let Some(value) = header {
                detail["headers"] = json!({"Retry-After": value});
            }
            for event in error_forms(detail) {
                let error = map_api_error(keep_open_error(event).await);
                assert_eq!(error.to_codex_protocol_error(), expected);
                assert_eq!(error.retry_delay(/*retry_count*/ 1), delay, "{code}");
            }
        }
        let event = json!({"type": "error", "headers": {"Retry-After": "9"}, "error": {"code": code, "headers": {"Retry-After": "3"}}});
        assert_eq!(
            map_api_error(keep_open_error(event).await).retry_delay(/*retry_count*/ 1),
            Some(Duration::from_secs(3))
        );
        let event =
            json!({"type": "error", "headers": {"Retry-After": "9"}, "error": {"code": code}});
        assert_eq!(
            map_api_error(keep_open_error(event).await).retry_delay(/*retry_count*/ 1),
            Some(Duration::from_secs(9))
        );
    }
}

#[tokio::test(start_paused = true)]
async fn retryable_failed_response_preserves_advice_before_sse_eof() {
    let event = json!({"type": "response.failed", "response": {"error": {"code": "rate_limit_exceeded", "message": "Try again in 35 seconds.", "headers": {"Retry-After": "2"}}}});
    let error = map_api_error(keep_open_error(event).await);
    assert_eq!(
        error.retry_delay(/*retry_count*/ 1),
        Some(Duration::from_secs(2))
    );
}
