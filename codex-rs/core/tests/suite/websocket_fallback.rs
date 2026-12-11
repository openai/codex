use anyhow::Result;
use codex_core::TurnInputRequest;
use codex_model_provider_info::WireApi;
use codex_otel::MetricsClient;
use codex_otel::MetricsConfig;
use codex_protocol::config_types::CollaborationMode;
use codex_protocol::config_types::ModeKind;
use codex_protocol::config_types::Settings;
use codex_protocol::models::PermissionProfile;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::ThreadSettingsOverrides;
use codex_protocol::user_input::UserInput;
use core_test_support::TempDirExt;
use core_test_support::responses;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_response_created;
use core_test_support::responses::mount_sse_once;
use core_test_support::responses::mount_sse_sequence;
use core_test_support::responses::sse;
use core_test_support::skip_if_no_network;
use core_test_support::test_codex::TestCodex;
use core_test_support::test_codex::local_requests;
use core_test_support::test_codex::test_codex;
use core_test_support::test_codex::turn_permission_fields;
use core_test_support::wait_for_event;
use pretty_assertions::assert_eq;
use tokio::time::Duration;
use tokio::time::timeout;
use wiremock::Mock;
use wiremock::ResponseTemplate;
use wiremock::http::Method;
use wiremock::matchers::method;
use wiremock::matchers::path_regex;

#[path = "websocket_fallback_close.rs"]
mod close_code;

pub(super) fn fallback_metrics() -> MetricsClient {
    MetricsClient::new(
        MetricsConfig::in_memory("test", "test", "1", Default::default()).with_runtime_reader(),
    )
    .expect("in-memory metrics")
}

pub(super) fn assert_fallback_metric(test: &TestCodex, reason: &str, http_status_code: &str) {
    super::client_websockets::assert_counter(
        &test
            .codex
            .session_telemetry()
            .snapshot_metrics()
            .expect("metrics snapshot"),
        "codex.transport.fallback_to_http",
        ["from_wire_api", "reason", "http_status_code"],
        &[(["responses_websocket", reason, http_status_code], 1)],
    );
}

#[tokio::test]
async fn websocket_fallback_switches_to_http_on_upgrade_required_connect() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = responses::start_sse_server().await;

    let response_mock = mount_sse_sequence(
        &server,
        vec![
            sse(vec![ev_response_created("resp-1"), ev_completed("resp-1")]),
            sse(vec![ev_response_created("resp-2"), ev_completed("resp-2")]),
        ],
    )
    .await;

    let mut builder = test_codex()
        .with_thread_extension(fallback_metrics())
        .with_config({
            let base_url = format!("{}/v1", server.uri());
            move |config| {
                config.model_provider.base_url = Some(base_url);
                config.model_provider.wire_api = WireApi::Responses;
                config.model_provider.supports_websockets = true;
                // If we don't treat 426 specially, the sampling loop would retry the WebSocket
                // handshake before switching to the HTTP transport.
                config.model_provider.stream_max_retries = Some(2);
                config.model_provider.request_max_retries = Some(0);
            }
        });
    let test = builder.build(&server).await?;

    test.submit_turn("hello").await?;
    tokio::time::pause();
    tokio::time::advance(Duration::from_mins(10)).await;
    tokio::time::resume();
    test.submit_turn("still here").await?;

    let requests = server.received_requests().await.unwrap_or_default();
    let websocket_attempts = requests
        .iter()
        .filter(|req| req.method == Method::GET && req.url.path().ends_with("/responses"))
        .count();
    let http_attempts = requests
        .iter()
        .filter(|req| req.method == Method::POST && req.url.path().ends_with("/responses"))
        .count();

    // The startup prewarm request sees 426 and immediately switches the session to HTTP fallback,
    // so the first turn goes straight to HTTP with no additional websocket connect attempt.
    assert_fallback_metric(&test, "unexpected_status", "426");
    assert_eq!(websocket_attempts, 1);
    assert_eq!(http_attempts, 2);
    assert_eq!(response_mock.requests().len(), 2);

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn websocket_fallback_switches_to_http_after_retries_exhausted() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = responses::start_mock_server().await;
    let response_mock = mount_sse_once(
        &server,
        sse(vec![ev_response_created("resp-1"), ev_completed("resp-1")]),
    )
    .await;

    let mut builder = test_codex().with_config({
        let base_url = format!("{}/v1", server.uri());
        move |config| {
            config.model_provider.base_url = Some(base_url);
            config.model_provider.wire_api = WireApi::Responses;
            config.model_provider.supports_websockets = true;
            config.model_provider.stream_max_retries = Some(2);
            config.model_provider.request_max_retries = Some(0);
        }
    });
    let test = builder.build(&server).await?;

    test.submit_turn("hello").await?;

    let requests = server.received_requests().await.unwrap_or_default();
    let websocket_attempts = requests
        .iter()
        .filter(|req| req.method == Method::GET && req.url.path().ends_with("/responses"))
        .count();
    let http_attempts = requests
        .iter()
        .filter(|req| req.method == Method::POST && req.url.path().ends_with("/responses"))
        .count();

    // Deferred request prewarm is attempted at startup.
    // The first turn then makes 3 websocket stream attempts (initial try + 2 retries),
    // after which fallback activates and the request is replayed over HTTP.
    assert_eq!(websocket_attempts, 4);
    assert_eq!(http_attempts, 1);
    assert_eq!(response_mock.requests().len(), 1);

    Ok(())
}

#[test_case::test_case(true, Some("invalid_workspace_selected"), 3, 0; "workspace denial on websocket")]
#[test_case::test_case(false, Some("invalid_workspace_selected"), 0, 2; "workspace denial on http")]
#[test_case::test_case(true, Some("codex_workspace_access_denied"), 3, 0; "workspace permission denied on websocket")]
#[test_case::test_case(true, Some("access_program_not_enabled"), 3, 0; "access program denial on websocket")]
#[test_case::test_case(false, Some("access_program_not_enabled"), 0, 2; "access program denial on http")]
#[test_case::test_case(true, None, 3, 4; "bare websocket and http denials")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn forbidden_responses_retry_only_without_an_explicit_access_denial(
    supports_websockets: bool,
    code: Option<&str>,
    expected_upgrades: u64,
    expected_posts: u64,
) -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = responses::start_mock_server().await;
    let mut denial = ResponseTemplate::new(403);
    if let Some(code) = code {
        denial = denial.set_body_json(serde_json::json!({"detail": {"code": code}}));
    }
    for (verb, count) in [("GET", expected_upgrades), ("POST", expected_posts)] {
        Mock::given(method(verb))
            .and(path_regex(".*/responses$"))
            .respond_with(denial.clone())
            .expect(count)
            .mount(&server)
            .await;
    }

    let test = test_codex()
        .with_thread_extension(fallback_metrics())
        .with_config(move |config| {
            config.model_provider.supports_websockets = supports_websockets;
            config.model_provider.stream_max_retries = Some(1);
            config.model_provider.request_max_retries = Some(1);
        })
        .build_with_auto_env(&server)
        .await?;

    // A WebSocket-enabled session also attempts a startup prewarm. A typed denial
    // should leave the next turn eligible for its own WebSocket attempt.
    test.submit_turn("first").await?;
    test.submit_turn("second").await?;
    if supports_websockets && code.is_none() {
        assert_fallback_metric(&test, "unexpected_status", "403");
    }
    server.verify().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn websocket_fallback_hides_first_websocket_retry_stream_error() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = responses::start_mock_server().await;
    let response_mock = mount_sse_once(
        &server,
        sse(vec![ev_response_created("resp-1"), ev_completed("resp-1")]),
    )
    .await;

    let mut builder = test_codex().with_config({
        let base_url = format!("{}/v1", server.uri());
        move |config| {
            config.model_provider.base_url = Some(base_url);
            config.model_provider.wire_api = WireApi::Responses;
            config.model_provider.supports_websockets = true;
            config.model_provider.stream_max_retries = Some(2);
            config.model_provider.request_max_retries = Some(0);
        }
    });
    let TestCodex {
        codex,
        session_configured,
        cwd,
        ..
    } = builder.build(&server).await?;
    let (sandbox_policy, permission_profile) =
        turn_permission_fields(PermissionProfile::Disabled, cwd.path());

    codex
        .start_or_steer_turn(
            TurnInputRequest::user_input(vec![UserInput::Text {
                text: "hello".into(),
                text_elements: Vec::new(),
            }])
            .with_thread_settings(ThreadSettingsOverrides {
                environments: Some(local_requests(cwd.abs())),
                approval_policy: Some(AskForApproval::Never),
                sandbox_policy: Some(sandbox_policy),
                permission_profile,
                collaboration_mode: Some(CollaborationMode {
                    mode: ModeKind::Default,
                    settings: Settings {
                        model: session_configured.model.clone(),
                        reasoning_effort: None,
                        developer_instructions: None,
                    },
                }),
                ..Default::default()
            }),
        )
        .await?;

    let mut stream_error_messages = Vec::new();
    loop {
        let event = timeout(Duration::from_secs(10), codex.next_event())
            .await
            .expect("timeout waiting for event")
            .expect("event stream ended unexpectedly")
            .msg;
        match event {
            EventMsg::StreamError(e) => stream_error_messages.push(e.message),
            EventMsg::TurnComplete(_) => break,
            _ => {}
        }
    }

    let expected_stream_errors = if cfg!(debug_assertions) {
        vec!["Reconnecting... 1/2", "Reconnecting... 2/2"]
    } else {
        vec!["Reconnecting... 2/2"]
    };
    assert_eq!(stream_error_messages, expected_stream_errors);
    assert_eq!(response_mock.requests().len(), 1);

    Ok(())
}

#[test_case::test_case(false; "sampling")]
#[test_case::test_case(true; "foreground compaction")]
#[tokio::test]
async fn websocket_fallback_retries_on_a_later_turn_after_cooldown(compact: bool) -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = responses::start_mock_server().await;
    Mock::given(method("GET"))
        .and(path_regex(".*/responses$"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    let response_mock = mount_sse_sequence(
        &server,
        vec![
            sse(vec![ev_response_created("resp-1"), ev_completed("resp-1")]),
            sse(vec![ev_response_created("resp-2"), ev_completed("resp-2")]),
            sse(vec![
                ev_response_created("resp-3"),
                responses::ev_assistant_message("summary", "Summary"),
                ev_completed("resp-3"),
            ]),
            sse(vec![ev_response_created("resp-4"), ev_completed("resp-4")]),
        ],
    )
    .await;

    let test = test_codex()
        .with_config(|config| {
            config.model_provider.name = "OpenAI-compatible test provider".to_string();
            config.model_provider.supports_websockets = true;
            config.model_provider.stream_max_retries = Some(0);
            config.model_provider.request_max_retries = Some(0);
        })
        .build_with_auto_env(&server)
        .await?;

    test.submit_turn("first").await?;
    test.submit_turn("second").await?;
    tokio::time::pause();
    tokio::time::advance(Duration::from_mins(5)).await;
    tokio::time::resume();
    if compact {
        test.codex.submit(Op::Compact).await?;
        wait_for_event(&test.codex, |event| {
            matches!(event, EventMsg::TurnComplete(_))
        })
        .await;
    } else {
        test.submit_turn("third").await?;
    }
    test.submit_turn("fourth").await?;

    let requests = server.received_requests().await.unwrap_or_default();
    let methods: Vec<_> = requests
        .iter()
        .filter(|req| req.url.path().ends_with("/responses"))
        .map(|req| req.method.as_str())
        .collect();
    // Startup prewarm, then one failed handshake and two HTTP turns per cooldown.
    assert_eq!(
        methods,
        ["GET", "GET", "POST", "POST", "GET", "POST", "POST"]
    );
    assert_eq!(response_mock.requests().len(), 4);

    Ok(())
}
