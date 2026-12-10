use super::*;
use codex_backend_client::ApiKeyResponseCost;
use codex_config::types::OtelExporterKind;
use codex_core::config::ConfigBuilder;
use codex_login::AuthCredentialsStoreMode;
use codex_login::AuthKeyringBackendKind;
use codex_login::CodexAuth;
use codex_login::login_with_api_key;
use codex_model_provider::create_model_provider;
use codex_model_provider_info::ModelProviderInfo;
use codex_otel::TelemetryAuthMode;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::TurnStartedEvent;
use pretty_assertions::assert_eq;
use tempfile::TempDir;
use test_case::test_case;
use tokio::time::timeout;
use tracing::instrument::WithSubscriber;
use tracing_subscriber::layer::SubscriberExt;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::ResponseTemplate;
use wiremock::matchers::header;
use wiremock::matchers::method;
use wiremock::matchers::path;

const TURN_COST_PATH: &str = "/v1/analytics/codex/turn-costs";

#[path = "turn_cost_worker_chatgpt_tests.rs"]
mod chatgpt;

#[tokio::test]
async fn worker_starts_with_otlp_metrics_exporter_without_log_exporter() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(TURN_COST_PATH))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "turns": []
        })))
        .expect(1)
        .mount(&server)
        .await;
    let codex_home = TempDir::new().expect("temporary Codex home");
    let mut config = ConfigBuilder::default()
        .codex_home(codex_home.path().to_path_buf())
        .build()
        .await
        .expect("test config");
    config.chatgpt_base_url = server.uri();
    config.otel.exporter = OtelExporterKind::None;
    config.otel.metrics_exporter = OtelExporterKind::OtlpGrpc {
        endpoint: server.uri(),
        headers: HashMap::new(),
        tls: None,
    };
    let auth_manager = AuthManager::from_auth_for_testing(CodexAuth::from_api_key("sk-test"));

    let worker = TurnCostWorker::spawn(Arc::new(config), auth_manager, /*runtime_auth*/ None)
        .expect("OTLP metrics exporter should enable turn-cost collection");
    wait_for_request_count(&server, /*expected*/ 1).await;
    worker.shutdown();
    server.verify().await;
}

#[tokio::test]
async fn handle_observes_only_matching_model_provider() {
    let codex_home = TempDir::new().expect("temporary Codex home");
    let mut config = ConfigBuilder::default()
        .codex_home(codex_home.path().to_path_buf())
        .build()
        .await
        .expect("test config");
    let model_provider = ModelProviderInfo {
        name: "provider-a".to_string(),
        base_url: Some("https://provider-a.example/v1".to_string()),
        ..Default::default()
    };
    config.model_provider = model_provider.clone();
    let config = Arc::new(config);
    let (sender, mut receiver) = mpsc::channel(OBSERVATION_CHANNEL_CAPACITY);
    let handle = TurnCostWorkerHandle {
        sender,
        backend: TurnCostBackend::ModelProvider(create_model_provider(
            model_provider.clone(),
            /*auth_manager*/ None,
        )),
        config: Arc::clone(&config),
    };
    let thread_id = ThreadId::new();
    let event = Event {
        id: "turn-1".to_string(),
        msg: EventMsg::TurnStarted(TurnStartedEvent {
            turn_attribution: None,
            turn_id: "turn-1".to_string(),
            client_turn_id: None,
            root_turn_id: None,
            trace_id: None,
            started_at: None,
            model_context_window: None,
            collaboration_mode_kind: Default::default(),
        }),
    };
    let mut mismatched_config = config.as_ref().clone();
    mismatched_config.model_provider = ModelProviderInfo {
        base_url: Some("https://provider-b.example/v1".to_string()),
        ..model_provider
    };

    handle.observe_event(thread_id, &mismatched_config, &event, || {
        panic!("telemetry should not be captured for a mismatched provider")
    });
    assert!(receiver.try_recv().is_err());

    handle.observe_event(thread_id, config.as_ref(), &event, || {
        test_session_telemetry(thread_id)
    });
    let observation = receiver.recv().await.expect("matching observation");
    assert_eq!(observation.thread_id, thread_id);
    assert_eq!(observation.turn_id, "turn-1");
    assert!(matches!(
        observation.kind,
        TurnCostObservationKind::Started { .. }
    ));
}

#[tokio::test]
async fn worker_waits_for_late_api_key_login() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(TURN_COST_PATH))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "turns": []
        })))
        .expect(1)
        .mount(&server)
        .await;
    let auth_home = TempDir::new().expect("temporary auth home");
    let auth_manager = auth_manager_at(auth_home.path()).await;
    let runtime = test_runtime(&server, Arc::clone(&auth_manager)).await;
    let (_sender, receiver) = mpsc::channel(OBSERVATION_CHANNEL_CAPACITY);
    let shutdown = CancellationToken::new();
    let mut task = tokio::spawn(runtime.run(receiver, shutdown.clone()));

    assert!(
        timeout(Duration::from_millis(/*millis*/ 50), &mut task)
            .await
            .is_err(),
        "worker exited while waiting for login"
    );
    login_with_api_key(
        auth_home.path(),
        "sk-test",
        AuthCredentialsStoreMode::File,
        AuthKeyringBackendKind::default(),
    )
    .expect("write API-key auth");
    assert!(auth_manager.reload().await);
    wait_for_request_count(&server, /*expected*/ 1).await;

    shutdown.cancel();
    task.await.expect("worker task");
    server.verify().await;
}

#[tokio::test]
async fn custom_provider_auth_failure_retries_without_auth_changes() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/analytics/codex/turn-costs"))
        .and(header("authorization", "Bearer sk-old"))
        .respond_with(ResponseTemplate::new(401))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/analytics/codex/turn-costs"))
        .and(header("authorization", "Bearer sk-new-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "turns": []
        })))
        .expect(1)
        .mount(&server)
        .await;

    let provider_auth_home = TempDir::new().expect("temporary provider auth home");
    login_with_api_key(
        provider_auth_home.path(),
        "sk-old",
        AuthCredentialsStoreMode::File,
        AuthKeyringBackendKind::default(),
    )
    .expect("write initial provider auth");
    let provider_auth_manager = auth_manager_at(provider_auth_home.path()).await;
    let codex_home = TempDir::new().expect("temporary Codex home");
    let mut config = ConfigBuilder::default()
        .codex_home(codex_home.path().to_path_buf())
        .build()
        .await
        .expect("test config");
    config.model_provider = ModelProviderInfo {
        name: "custom-provider".to_string(),
        base_url: Some(server.uri()),
        requires_openai_auth: true,
        ..Default::default()
    };
    let backend = TurnCostBackend::ModelProvider(create_model_provider(
        config.model_provider.clone(),
        Some(Arc::clone(&provider_auth_manager)),
    ));
    let runtime = WorkerRuntime {
        config: Arc::new(config),
        backend,
        turns: HashMap::new(),
        runtime_auth: None,
    };
    assert_eq!(
        runtime.probe_backend().await,
        BackendAvailability::RetryProbe
    );
    login_with_api_key(
        provider_auth_home.path(),
        "sk-new-token",
        AuthCredentialsStoreMode::File,
        AuthKeyringBackendKind::default(),
    )
    .expect("update provider auth");
    provider_auth_manager.reload().await;
    assert_eq!(runtime.probe_backend().await, BackendAvailability::Ready);

    server.verify().await;
}

#[test_case(CodexAuth::create_dummy_chatgpt_auth_for_testing(), None; "chatgpt login")]
#[test_case(
    CodexAuth::from_api_key("sk-test"),
    Some("credential_export = { command = 'unused-gateway-test-command' }\nopenai_delivery = { kind = 'header', name = 'x-inference-auth' }");
    "forwarded credentials"
)]
#[tokio::test]
async fn custom_provider_skips_turn_costs_for_unsupported_auth(
    auth: CodexAuth,
    gateway_settings: Option<&str>,
) {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/analytics/codex/turn-costs"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    let auth_manager = AuthManager::from_auth_for_testing(auth);
    let codex_home = TempDir::new().expect("temporary Codex home");
    let mut config = ConfigBuilder::default()
        .codex_home(codex_home.path().to_path_buf())
        .build()
        .await
        .expect("test config");
    config.model_provider = ModelProviderInfo {
        name: "custom-provider".to_string(),
        base_url: Some(server.uri()),
        requires_openai_auth: true,
        gateway_oauth: gateway_settings
            .map(|settings| toml::from_str(settings).expect("test gateway configuration")),
        ..Default::default()
    };
    let backend = TurnCostBackend::ModelProvider(create_model_provider(
        config.model_provider.clone(),
        Some(Arc::clone(&auth_manager)),
    ));
    let runtime = WorkerRuntime {
        config: Arc::new(config),
        backend,
        turns: HashMap::new(),
        runtime_auth: None,
    };

    assert_eq!(runtime.probe_backend().await, BackendAvailability::Disabled);
    let requests = server.received_requests().await.expect("received requests");
    assert!(requests.is_empty());
}

#[tokio::test]
async fn transient_probe_failure_keeps_worker_alive() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(TURN_COST_PATH))
        .respond_with(ResponseTemplate::new(500).set_body_string("temporary failure"))
        .expect(1)
        .mount(&server)
        .await;
    let auth_manager = AuthManager::from_auth_for_testing(CodexAuth::from_api_key("sk-test"));
    let runtime = test_runtime(&server, Arc::clone(&auth_manager)).await;
    let backend_availability = runtime.probe_backend().await;
    assert_eq!(backend_availability, BackendAvailability::RetryProbe);
    let (_sender, receiver) = mpsc::channel(OBSERVATION_CHANNEL_CAPACITY);
    let shutdown = CancellationToken::new();
    let auth_changes = Some(auth_manager.auth_change_receiver());
    let mut task = tokio::spawn(runtime.run_with_backend_availability(
        receiver,
        shutdown.clone(),
        auth_changes,
        backend_availability,
    ));

    assert!(
        timeout(Duration::from_millis(/*millis*/ 50), &mut task)
            .await
            .is_err(),
        "worker exited after a transient probe failure"
    );

    shutdown.cancel();
    task.await.expect("worker task");
    server.verify().await;
}

#[tokio::test]
async fn priced_cost_uses_telemetry_captured_before_thread_removal() {
    let server = MockServer::start().await;
    let auth_manager = AuthManager::from_auth_for_testing(CodexAuth::from_api_key("sk-test"));
    let mut runtime = test_runtime(&server, auth_manager).await;
    let thread_id = ThreadId::new();
    let turn_id = "turn-1";

    runtime.record_observation(TurnCostObservation {
        thread_id,
        turn_id: turn_id.to_string(),
        kind: TurnCostObservationKind::Started {
            session_telemetry: Box::new(test_session_telemetry(thread_id)),
        },
    });
    runtime.record_observation(TurnCostObservation {
        thread_id,
        turn_id: turn_id.to_string(),
        kind: TurnCostObservationKind::ResponseCompleted {
            response_id: "resp-one".to_string(),
        },
    });
    runtime.record_observation(TurnCostObservation {
        thread_id,
        turn_id: turn_id.to_string(),
        kind: TurnCostObservationKind::Finished { interrupted: false },
    });

    runtime.process_turn_cost(
        turn_id,
        &ApiKeyTurnCost {
            turn_id: turn_id.to_string(),
            status: ApiKeyTurnCostStatus::Priced,
            total_usd: Some("1.25".to_string()),
            event_count: Some(1),
            responses: None,
            model: Some("gpt-5.6".to_string()),
            speed: Some("fast".to_string()),
            reasoning_effort: Some("high".to_string()),
        },
    );

    assert_eq!(runtime.turns.len(), 0);
}

#[tokio::test]
async fn priced_cost_waits_for_every_response_when_response_costs_are_available() {
    let server = MockServer::start().await;
    let auth_manager = AuthManager::from_auth_for_testing(CodexAuth::from_api_key("sk-test"));
    let mut runtime = test_runtime(&server, auth_manager).await;
    let thread_id = ThreadId::new();
    let turn_id = "turn-1";

    runtime.turns.insert(
        turn_id.to_string(),
        TurnCostEntry {
            thread_id,
            session_telemetry: test_session_telemetry(thread_id),
            expected_response_ids: HashSet::from(["resp-one".to_string(), "resp-two".to_string()]),
            status: TurnCostStatus::Completed,
            next_poll_at: Instant::now(),
            attempt_count: 0,
        },
    );

    let mut cost = ApiKeyTurnCost {
        turn_id: turn_id.to_string(),
        status: ApiKeyTurnCostStatus::Priced,
        total_usd: Some("1.25".to_string()),
        event_count: Some(2),
        responses: Some(vec![ApiKeyResponseCost {
            response_id: "resp-one".to_string(),
            total_usd: "1.25".to_string(),
        }]),
        model: Some("gpt-5.6".to_string()),
        speed: Some("fast".to_string()),
        reasoning_effort: Some("high".to_string()),
    };
    runtime.process_turn_cost(turn_id, &cost);

    let entry = runtime.turns.get(turn_id).expect("turn remains tracked");
    assert_eq!(entry.attempt_count, 1);

    cost.event_count = None;
    cost.responses
        .as_mut()
        .expect("response costs")
        .push(ApiKeyResponseCost {
            response_id: "resp-two".to_string(),
            total_usd: "0.50".to_string(),
        });
    runtime.process_turn_cost(turn_id, &cost);

    assert_eq!(runtime.turns.len(), 0);
}

async fn test_runtime(server: &MockServer, auth_manager: Arc<AuthManager>) -> WorkerRuntime {
    let codex_home = TempDir::new().expect("temporary Codex home");
    let mut config = ConfigBuilder::default()
        .codex_home(codex_home.path().to_path_buf())
        .build()
        .await
        .expect("test config");
    config.chatgpt_base_url = server.uri();
    let backend = TurnCostBackend::OpenAi(Arc::clone(&auth_manager));
    WorkerRuntime {
        config: Arc::new(config),
        backend,
        turns: HashMap::new(),
        runtime_auth: None,
    }
}

async fn auth_manager_at(codex_home: &std::path::Path) -> Arc<AuthManager> {
    Arc::new(
        AuthManager::new(
            codex_home.to_path_buf(),
            /*enable_codex_api_key_env*/ false,
            AuthCredentialsStoreMode::File,
            /*forced_chatgpt_workspace_id*/ None,
            /*chatgpt_base_url*/ None,
            AuthKeyringBackendKind::default(),
            codex_login::test_support::transport_default_auth_route_config(),
        )
        .await,
    )
}

fn test_session_telemetry(thread_id: ThreadId) -> SessionTelemetry {
    SessionTelemetry::new(
        thread_id,
        "gpt-5.6",
        "gpt-5.6",
        /*account_id*/ None,
        /*account_email*/ None,
        Some(TelemetryAuthMode::ApiKey),
        "test".to_string(),
        /*log_user_prompts*/ false,
        "test".to_string(),
        SessionSource::Cli,
    )
}

async fn wait_for_request_count(server: &MockServer, expected: usize) {
    timeout(Duration::from_secs(/*secs*/ 15), async {
        loop {
            let requests = server.received_requests().await.unwrap_or_default();
            if requests.len() >= expected {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("timed out waiting for turn-cost request");
}

#[test_case(500; "HTTP failure")]
#[test_case(200; "decode failure")]
#[tokio::test]
async fn turn_cost_failures_do_not_log_response_bodies(status: u16) {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(TURN_COST_PATH))
        .respond_with(
            ResponseTemplate::new(status).set_body_string("private-workspace-response-marker"),
        )
        .expect(2)
        .mount(&server)
        .await;
    let mut runtime = test_runtime(
        &server,
        AuthManager::from_auth_for_testing(CodexAuth::from_api_key("sk-test")),
    )
    .await;
    let capture = tempfile::NamedTempFile::new().expect("log capture");
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(Arc::new(capture.reopen().expect("log writer")))
        .finish();
    // A parallel test can first register this callsite without a subscriber.
    // Keep two dispatchers alive so it cannot globally disable our log capture.
    let _parallel_dispatch = tracing::Dispatch::new(
        tracing_subscriber::registry().with(tracing_subscriber::filter::LevelFilter::OFF),
    );
    async {
        assert_eq!(
            runtime.probe_backend().await,
            BackendAvailability::RetryProbe
        );
        runtime.poll_entries(&["turn-1".to_string()]).await;
    }
    .with_subscriber(subscriber)
    .await;
    let logs = std::fs::read_to_string(capture.path()).expect("captured logs");
    assert!(logs.contains("backend availability check failed temporarily"));
    assert!(logs.contains("failed to query turn costs"));
    assert!(!logs.contains("private-workspace-response-marker"));
    server.verify().await;
}

#[path = "turn_cost_worker_runtime_auth_tests.rs"]
mod runtime_auth;
