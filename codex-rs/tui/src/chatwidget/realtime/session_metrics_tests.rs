//! Failure accounting distinguishes internal retry cleanup from a requested stop.

use super::super::StartupRetry;
use super::*;
use crate::system_sleep::publish;
use codex_otel::MetricsClient;
use codex_otel::MetricsConfig;
use opentelemetry_sdk::metrics::InMemoryMetricExporter;
use opentelemetry_sdk::metrics::data::AggregatedMetrics;
use opentelemetry_sdk::metrics::data::MetricData;
use pretty_assertions::assert_eq;
use std::collections::BTreeMap;
use std::time::Duration;
use std::time::Instant;

async fn chat_with_in_memory_metrics()
-> (ChatWidget, tokio::sync::mpsc::UnboundedReceiver<AppCommand>) {
    let (mut chat, _sender, _events, ops) = make_chatwidget_manual_with_sender().await;
    let metrics = MetricsClient::new(
        MetricsConfig::in_memory(
            "test",
            "codex-cli",
            env!("CARGO_PKG_VERSION"),
            InMemoryMetricExporter::default(),
        )
        .with_runtime_reader(),
    )
    .expect("in-memory metrics should initialize");
    chat.session_telemetry = chat
        .session_telemetry
        .clone()
        .with_metrics_without_metadata_tags(metrics);
    (chat, ops)
}

fn duration_summary(data: &AggregatedMetrics) -> (BTreeMap<String, String>, f64) {
    match data {
        AggregatedMetrics::F64(MetricData::Histogram(histogram)) => {
            let datapoint = histogram
                .data_points()
                .next()
                .expect("voice duration should have one datapoint");
            (
                datapoint
                    .attributes()
                    .map(|attribute| {
                        (
                            attribute.key.as_str().to_string(),
                            attribute.value.as_str().to_string(),
                        )
                    })
                    .collect(),
                datapoint.sum(),
            )
        }
        _ => panic!("voice duration should be an f64 histogram"),
    }
}

fn recorded_duration(chat: &ChatWidget) -> (BTreeMap<String, String>, f64) {
    let metrics = chat
        .session_telemetry
        .snapshot_metrics()
        .expect("runtime metrics snapshot should be available");
    let duration = metrics
        .scope_metrics()
        .flat_map(opentelemetry_sdk::metrics::data::ScopeMetrics::metrics)
        .find(|metric| metric.name() == "codex.voice.session.duration")
        .expect("voice duration metric should be recorded");
    duration_summary(duration.data())
}

fn assert_system_sleep_duration(chat: &ChatWidget) {
    assert_eq!(
        recorded_duration(chat),
        (
            BTreeMap::from([
                ("end_reason".to_string(), "system_sleep".to_string()),
                ("outcome".to_string(), "success".to_string()),
            ]),
            2_000.0,
        )
    );
}

#[tokio::test]
async fn terminal_error_during_retry_cleanup_records_one_failure() {
    for (retry, expected_failure) in [
        (StartupRetry::WaitingForStop, true),
        (StartupRetry::Used, false),
    ] {
        let (mut chat, _sender, _events, _ops) = make_chatwidget_manual_with_sender().await;
        activate_voice(&mut chat);
        chat.realtime_conversation.phase = RealtimeConversationPhase::Stopping;
        chat.realtime_conversation.startup_retry = retry;

        chat.on_realtime_error(
            "connection lost".into(),
            RealtimeFailureCause::ConnectionUnknown,
        );

        assert_eq!(
            chat.realtime_conversation.failure_recorded,
            expected_failure
        );
        chat.on_realtime_error(
            "duplicate error".into(),
            RealtimeFailureCause::ConnectionUnknown,
        );
        assert_eq!(
            chat.realtime_conversation.failure_recorded,
            expected_failure
        );
    }
}

#[tokio::test]
async fn completed_voice_duration_uses_terminal_success_or_failure_outcome() {
    for (failed, expected_outcome) in [(false, "success"), (true, "failure")] {
        let (mut chat, _ops) = chat_with_in_memory_metrics().await;
        activate_voice(&mut chat);
        chat.realtime_conversation.active_since = Some(Instant::now());
        chat.capture_realtime_session_duration();
        if failed {
            chat.record_realtime_disconnect_failure();
        }

        chat.reset_realtime_conversation();

        let metrics = chat
            .session_telemetry
            .snapshot_metrics()
            .expect("runtime metrics snapshot should be available");
        let duration = metrics
            .scope_metrics()
            .flat_map(opentelemetry_sdk::metrics::data::ScopeMetrics::metrics)
            .find(|metric| metric.name() == "codex.voice.session.duration")
            .expect("voice duration metric should be recorded");
        let duration_attributes = duration_summary(duration.data()).0;
        assert_eq!(
            duration_attributes,
            BTreeMap::from([("outcome".to_string(), expected_outcome.to_string())])
        );

        let failure = metrics
            .scope_metrics()
            .flat_map(opentelemetry_sdk::metrics::data::ScopeMetrics::metrics)
            .find(|metric| metric.name() == "codex.voice.session.failure");
        if failed {
            let failure_attributes = match failure
                .expect("failed voice session should record a failure")
                .data()
            {
                AggregatedMetrics::U64(MetricData::Sum(sum)) => sum
                    .data_points()
                    .next()
                    .expect("voice failure should have one datapoint")
                    .attributes()
                    .map(|attribute| {
                        (
                            attribute.key.as_str().to_string(),
                            attribute.value.as_str().to_string(),
                        )
                    })
                    .collect::<BTreeMap<_, _>>(),
                _ => panic!("voice failure should be a u64 sum"),
            };
            assert_eq!(
                failure_attributes,
                BTreeMap::from([
                    ("cause".to_string(), "app_server_disconnect".to_string()),
                    ("phase".to_string(), "active".to_string()),
                ])
            );
        } else {
            assert!(failure.is_none());
        }
    }
}

#[tokio::test]
async fn system_sleep_records_success_duration_with_end_reason() {
    let (mut chat, mut ops) = chat_with_in_memory_metrics().await;
    let thread_id = activate_voice(&mut chat);
    #[cfg(target_os = "linux")]
    {
        chat.realtime_conversation.sleep_session =
            Some(chat.app_event_tx.system_sleep.linux.start_voice());
    }
    publish(&chat.app_event_tx.system_sleep);
    let observed = chat.app_event_tx.system_sleep.observed_at().unwrap();
    chat.realtime_conversation.active_since = Some(observed - Duration::from_secs(2));
    // Another app starting a session must not consume or reset our observation.
    let (mut other, _) = chat_with_in_memory_metrics().await;
    activate_voice(&mut other);
    other.on_system_sleep();
    assert_eq!(
        other.realtime_conversation.phase,
        RealtimeConversationPhase::Active
    );
    chat.on_system_sleep();

    assert!(matches!(
        ops.try_recv(),
        Ok(AppCommand::RealtimeConversationStop { thread_id: stopped }) if stopped == thread_id
    ));
    assert_system_sleep_duration(&chat);
    #[cfg(target_os = "linux")]
    assert!(chat.realtime_conversation.sleep_session.is_some());
    chat.realtime_stop_submitted();
    #[cfg(target_os = "linux")]
    assert!(chat.realtime_conversation.sleep_session.is_none());
    chat.toggle_realtime_conversation();
    assert!(ops.try_recv().is_err());
    chat.on_realtime_conversation_closed(Some("requested".into()));
    // The first snapshot drained the delta reader. Close must not count the session twice.
    let after_close = chat.session_telemetry.snapshot_metrics().unwrap();
    assert!(
        !after_close
            .scope_metrics()
            .flat_map(opentelemetry_sdk::metrics::data::ScopeMetrics::metrics)
            .any(|metric| matches!(
                metric.name(),
                "codex.voice.session.duration" | "codex.voice.session.ended"
            ))
    );
}

#[tokio::test]
async fn realtime_terminal_after_latched_system_sleep_records_the_observation_time() {
    for disconnect in [false, true] {
        let (mut chat, mut ops) = chat_with_in_memory_metrics().await;
        let thread_id = activate_voice(&mut chat);
        publish(&chat.app_event_tx.system_sleep);
        let first = chat.app_event_tx.system_sleep.observed_at().unwrap();
        chat.realtime_conversation.active_since = Some(first - Duration::from_secs(2));
        publish(&chat.app_event_tx.system_sleep);
        if disconnect {
            chat.pause_for_disconnect();
        } else {
            chat.on_realtime_conversation_closed(Some("transport_closed".into()));
            chat.on_system_sleep();
            assert_eq!(
                ops.try_recv().unwrap(),
                AppCommand::RealtimeConversationStop { thread_id }
            );
            assert!(ops.try_recv().is_err());
            assert!(chat.waiting_for_sleep_stop());
            chat.realtime_stop_submitted();
            chat.on_realtime_conversation_closed(Some("requested".into()));
        }
        assert_system_sleep_duration(&chat);
    }
}

#[tokio::test]
async fn queued_terminal_outcome_precedes_sleep_even_when_reconnect_resets_the_session() {
    for (failure, reconnect) in [(true, true), (false, true), (false, false)] {
        let (mut chat, _ops) = chat_with_in_memory_metrics().await;
        let thread_id = activate_voice(&mut chat).to_string();
        let terminal = if failure {
            ServerNotification::ThreadRealtimeError(
                codex_app_server_protocol::ThreadRealtimeErrorNotification {
                    thread_id,
                    message: "earlier error".into(),
                },
            )
        } else {
            ServerNotification::ThreadRealtimeClosed(
                codex_app_server_protocol::ThreadRealtimeClosedNotification {
                    thread_id,
                    reason: Some("requested".into()),
                },
            )
        };
        chat.observe_realtime_terminal(&terminal);
        publish(&chat.app_event_tx.system_sleep);
        if reconnect {
            chat.pause_for_disconnect();
        } else {
            chat.handle_server_notification(terminal, /*replay_kind*/ None);
        }
        let outcome = if failure { "failure" } else { "success" };
        assert_eq!(
            recorded_duration(&chat).0,
            BTreeMap::from([("outcome".to_string(), outcome.to_string())])
        );
    }
}
