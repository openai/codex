//! Exercises lag expiry through tool admission and real classifier transports.

use crate::async_scorer::conversation::ConversationBackend;

use super::*;
use crate::async_scorer::sampler::tests::RecordingMetrics;
use crate::async_scorer::sampler::tests::sampler_config;
use pretty_assertions::assert_eq;

async fn install_sampler(
    store: &ExtensionData,
    server: &responses::WebSocketTestServer,
) -> Result<Arc<RecordingMetrics>> {
    let metrics = Arc::new(RecordingMetrics::default());
    let mut config = sampler_config(
        proxy_websocket_servers_with_http(
            &[server],
            ProxyPrewarmLimit::AllConnections,
            /*http_url*/ None,
        )
        .await?,
    );
    config.metrics = Some(metrics.clone());
    store.insert(LunaSampler::new(config));
    let sampler = store.get::<LunaSampler>().unwrap();
    sampler.prewarm().await;
    store.remove::<ConversationBackend>();
    ConversationBackend::install(
        store,
        ConversationBackend::new(sampler, /*revision*/ 0, /*metrics*/ None),
    );
    Ok(metrics)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_classifications_close_the_transport_without_invalidating_scores() -> Result<()> {
    skip_if_no_network!(Ok(()));
    for (max_lag, early_score) in [(0, false), (2, false), (4, false), (2, true)] {
        let fixture = GuardianFailureFixture::with_config(&format!(
            "[features.guardianv2]\nmax_tool_call_lag = {max_lag}"
        ))
        .await?;
        let mut events = vec![responses::ev_response_created("stale")];
        if early_score {
            events.push(responses::ev_output_text_delta("low"));
        }
        let server =
            responses::start_websocket_server_with_headers(vec![WebSocketConnectionConfig {
                // Rejected interruption exercises the close fallback.
                requests: vec![
                    events,
                    vec![json!({
                        "type": "response.interrupt.failed",
                        "response_id": "stale",
                        "error": {"code": "interrupt_not_supported"},
                    })],
                    // Keep reading until the client closes; no third request is expected.
                    Vec::new(),
                ],
                response_headers: Vec::new(),
                accept_delay: None,
                close_after_requests: true,
            }])
            .await;
        let store = fixture.test.codex.thread_extension_data();
        let metrics = install_sampler(store, &server).await?;
        let progress = ConversationBackend::for_turn(store, store)
            .map(|cache| Arc::clone(&cache.progress))
            .unwrap();
        let mut updates = progress.updates.subscribe();
        fixture.score_tool(ToolName::plain("read_file")).await;
        if early_score {
            tokio::time::timeout(ASYNC_TEST_TIMEOUT, async {
                while progress.inspect(/*call_id*/ None).action_risk != Some(0.0) {
                    updates
                        .changed()
                        .await
                        .expect("score progress remains live");
                }
            })
            .await?;
        }
        tokio::time::timeout(
            ASYNC_TEST_TIMEOUT,
            server.wait_for_request(/*connection_index*/ 0, /*request_index*/ 0),
        )
        .await?;
        let score = cached_score(store);
        let mut expected = progress.inspect(/*call_id*/ None);
        for _ in 0..max_lag {
            observe_unscored_call(&progress, store);
        }
        // The running classifier must not send an interrupt at the reusable boundary.
        assert!(
            tokio::time::timeout(
                Duration::from_millis(250),
                server.wait_for_request(/*connection_index*/ 0, /*request_index*/ 1),
            )
            .await
            .is_err(),
            "classifier interrupted inside its configured lag window"
        );
        observe_unscored_call(&progress, store);
        assert!(
            server
                .wait_for_closed_connections(/*expected*/ 1, ASYNC_TEST_TIMEOUT)
                .await
        );
        assert_eq!(server.single_connection().len(), 2);
        expected.lag += max_lag + 1;
        assert_eq!(progress.inspect(/*call_id*/ None), expected);
        assert_eq!(cached_score(store), score);

        let (outcome, failure_reason) = if early_score {
            ("success", "none")
        } else {
            ("superseded", "superseded")
        };
        // Socket closure can precede the sampling task recording its outcome.
        tokio::time::timeout(ASYNC_TEST_TIMEOUT, metrics.1.notified()).await?;
        metrics.assert_outcome(outcome, /*attempts*/ 1, failure_reason);

        fixture.test.codex.shutdown_and_wait().await?;
        server.shutdown().await;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn thread_stop_waits_for_interrupted_classifier_usage() -> Result<()> {
    skip_if_no_network!(Ok(()));
    // The transport treats an acknowledged interruption as a normal stop.
    for (reason, incomplete_error) in [("interrupted", false), ("max_output_tokens", true)] {
        let fixture = GuardianFailureFixture::new().await?;
        let mut incomplete =
            responses::ev_completed_with_tokens("interrupted", /*total_tokens*/ 42);
        incomplete["type"] = json!("response.incomplete");
        incomplete["response"]["incomplete_details"] = json!({"reason": reason});
        let server = responses::start_websocket_server(vec![vec![
            vec![responses::ev_response_created("interrupted")],
            vec![
                json!({"type": "response.interrupt.accepted", "response_id": "interrupted"}),
                incomplete,
            ],
        ]])
        .await;
        let store = fixture.test.codex.thread_extension_data();
        install_sampler(store, &server).await?;
        fixture.score_tool(ToolName::plain("read_file")).await;
        tokio::time::timeout(
            ASYNC_TEST_TIMEOUT,
            server.wait_for_request(/*connection_index*/ 0, /*request_index*/ 0),
        )
        .await?;
        tokio::time::timeout(
            ASYNC_TEST_TIMEOUT,
            fixture.registry.thread_lifecycle_contributors()[0].on_thread_stop(
                codex_extension_api::ThreadStopInput {
                    session_store: &fixture.session_store,
                    thread_store: store,
                },
            ),
        )
        .await?;
        fixture.test.codex.ensure_rollout_materialized().await;
        let history = fixture
            .test
            .codex
            .load_history(/*include_archived*/ false)
            .await?;
        let response = classifier_response(history.items, "interrupted");
        let attribution = response.guardian.expect("classifier attribution");
        assert_eq!(attribution.incomplete_error, incomplete_error);
        assert_eq!(
            response.token_usage.expect("reported usage").total_tokens,
            42
        );
        fixture.test.codex.shutdown_and_wait().await?;
        server.shutdown().await;
    }
    Ok(())
}
