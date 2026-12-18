#![cfg(test)]

//! Model fallback wire contract, logical completion, and best-effort delivery.

use crate::AnalyticsEventsClient;
use crate::AppServerRpcTransport;
use crate::CodexModelFallbackEvent;
use crate::ModelFallbackMode;
use crate::ModelFallbackOutcome;
use crate::ModelFallbackPhase;
use crate::ModelFallbackSkipReason;
use crate::events::TrackEventRequest;
use crate::facts::AnalyticsFact;
use crate::facts::CustomAnalyticsFact;
use crate::reducer::AnalyticsReducer;
use crate::tests::support::ingest_turn_prerequisites;
use crate::tests::support::sample_initialize_fact;
use crate::tests::support::sample_runtime_metadata;
use crate::tests::support::sample_thread_resume_response;
use crate::tests::support::sample_thread_start_response;
use crate::tests::support::sample_turn_completed_notification;
use crate::tests::support::sample_turn_start_request;
use crate::tests::support::sample_turn_start_response;
use codex_app_server_protocol::RequestId;
use codex_app_server_protocol::ServerNotification;
use codex_app_server_protocol::ThreadArchivedNotification;
use codex_app_server_protocol::TurnStatus;
use codex_login::AuthManager;
use codex_login::CodexAuth;
use codex_protocol::turn_input::CyberAccessProgram;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::ResponseTemplate;
use wiremock::matchers::path;

fn fallback(phase: ModelFallbackPhase) -> CodexModelFallbackEvent {
    CodexModelFallbackEvent {
        thread_id: "thread-2".to_string(),
        turn_id: "turn-2".to_string(),
        recovery_id: "6979ef8a-2b40-4d0b-b362-eab33d117806".to_string(),
        policy_version: "daybreak_blue_v1",
        source_model: "model-a".to_string(),
        target_model: Some("model-b".to_string()),
        mode: ModelFallbackMode::Auto,
        requested_program: Some(CyberAccessProgram::DaybreakBlue),
        resolved_program: None,
        phase,
    }
}

#[tokio::test]
async fn recovered_turn_keeps_the_original_block_and_one_terminal_event() {
    let mut reducer = AnalyticsReducer::default();
    let mut events = Vec::new();
    ingest_turn_prerequisites(
        &mut reducer,
        &mut events,
        /*include_initialize*/ true,
        /*include_resolved_config*/ true,
        /*include_started*/ true,
        /*include_token_usage*/ true,
    )
    .await;

    // Another client resumes on a different runtime before the fallback starts.
    // Each phase must still use the metadata from connection 7, which started the turn.
    reducer
        .ingest(sample_initialize_fact(/*connection_id*/ 11), &mut events)
        .await;
    reducer
        .ingest(
            AnalyticsFact::ClientResponse {
                connection_id: 11,
                request_id: RequestId::Integer(1),
                response: Box::new(sample_thread_resume_response(
                    "thread-2", /*ephemeral*/ false, "model-a",
                )),
                thread_originator: None,
            },
            &mut events,
        )
        .await;
    assert!(matches!(
        events.as_slice(),
        [TrackEventRequest::ThreadInitialized(_)]
    ));
    events.clear();

    // A turn/start from the resumed connection can return the existing turn ID.
    for fact in [
        AnalyticsFact::ClientRequest {
            connection_id: 11,
            request_id: RequestId::Integer(2),
            request: Box::new(sample_turn_start_request("thread-2", /*request_id*/ 2)),
        },
        AnalyticsFact::ClientResponse {
            connection_id: 11,
            request_id: RequestId::Integer(2),
            response: Box::new(sample_turn_start_response("turn-2")),
            thread_originator: None,
        },
    ] {
        reducer.ingest(fact, &mut events).await;
    }

    for (phase, expected) in [
        (
            ModelFallbackPhase::Evaluated { skip_reason: None },
            json!({"phase": "evaluated", "skip_reason": null}),
        ),
        (
            ModelFallbackPhase::RetryStarted,
            json!({"phase": "retry_started"}),
        ),
        (
            ModelFallbackPhase::RetryFinished {
                outcome: ModelFallbackOutcome::Answered,
                duration_ms: 812,
            },
            json!({"phase": "retry_finished", "outcome": "answered", "duration_ms": 812}),
        ),
    ] {
        reducer
            .ingest(
                AnalyticsFact::Custom(CustomAnalyticsFact::ModelFallback {
                    event: Box::new(fallback(phase)),
                    occurred_at_ms: 1_700_000_000_000,
                }),
                &mut events,
            )
            .await;
        let mut params = json!({
            "schema_version": 1,
            "thread_id": "thread-2",
            "turn_id": "turn-2",
            "session_id": "session-thread-2",
            "app_server_client": {
                "product_client_id": "codex-tui",
                "client_name": "codex-tui",
                "client_version": "1.0.0",
                "rpc_transport": "stdio",
                "experimental_api_enabled": null,
            },
            "runtime": sample_runtime_metadata(),
            "recovery_id": "6979ef8a-2b40-4d0b-b362-eab33d117806",
            "policy_version": "daybreak_blue_v1",
            "source_model": "model-a",
            "target_model": "model-b",
            "mode": "auto",
            "requested_program": "daybreak_blue",
            "resolved_program": null,
            "occurred_at_ms": 1_700_000_000_000_u64,
        });
        params
            .as_object_mut()
            .unwrap()
            .extend(expected.as_object().unwrap().clone());
        assert_eq!(
            serde_json::to_value(&events).unwrap(),
            json!([{"event_type": "codex_model_fallback", "event_params": params}])
        );
        events.clear();
    }
    reducer
        .ingest(
            AnalyticsFact::Notification(Box::new(sample_turn_completed_notification(
                "thread-2",
                "turn-2",
                TurnStatus::Completed,
                /*codex_error_info*/ None,
            ))),
            &mut events,
        )
        .await;
    // Ordinary turn analytics still follow the latest turn/start response.
    assert!(matches!(
        events.as_slice(),
        [TrackEventRequest::TurnEvent(event)]
            if matches!(event.event_params.app_server_client.rpc_transport, AppServerRpcTransport::Websocket)
    ));
    events.clear();

    // A delayed outcome must not pick up the thread's current connection.
    reducer
        .ingest(
            AnalyticsFact::Custom(CustomAnalyticsFact::ModelFallback {
                event: Box::new(fallback(ModelFallbackPhase::RetryFinished {
                    outcome: ModelFallbackOutcome::Answered,
                    duration_ms: 812,
                })),
                occurred_at_ms: 1_700_000_000_001,
            }),
            &mut events,
        )
        .await;
    assert!(events.is_empty());
}

#[tokio::test]
async fn failed_delivery_does_not_replay_or_block_subsequent_events() {
    let server = MockServer::start().await;
    Mock::given(path("/codex/analytics-events/events"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;
    let client = AnalyticsEventsClient::new(
        AuthManager::from_auth_for_testing(CodexAuth::create_dummy_chatgpt_auth_for_testing()),
        server.uri(),
        /*analytics_enabled*/ Some(true),
    );
    client.record_fact(sample_initialize_fact(/*connection_id*/ 7));
    client.track_response(
        /*connection_id*/ 7,
        RequestId::Integer(1),
        &sample_thread_start_response("thread-2", /*ephemeral*/ false, "model-a"),
    );
    client.track_model_fallback(CodexModelFallbackEvent {
        mode: ModelFallbackMode::Offer,
        target_model: None,
        requested_program: None,
        ..fallback(ModelFallbackPhase::Evaluated {
            skip_reason: Some(ModelFallbackSkipReason::NoEligibleTarget),
        })
    });
    client.track_notification(&ServerNotification::ThreadArchived(
        ThreadArchivedNotification {
            thread_id: "thread-2".to_string(),
        },
    ));
    client.flush().await;

    let requests = server.received_requests().await.unwrap();
    let event_types = requests
        .iter()
        .map(|request| request.body_json::<Value>().unwrap()["events"][0]["event_type"].clone())
        .collect::<Vec<_>>();
    assert_eq!(
        event_types,
        vec![
            "codex_thread_initialized",
            "codex_model_fallback",
            "codex_thread_archive_event"
        ]
    );
    let body = requests[1].body_json::<Value>().unwrap();
    let params = &body["events"][0]["event_params"];
    assert_eq!(params["skip_reason"], "no_eligible_target");
    assert!(params["target_model"].is_null());
    assert!(params["occurred_at_ms"].is_u64());
}
