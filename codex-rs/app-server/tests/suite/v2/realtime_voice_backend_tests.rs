//! Exercises Voice Backend admission and isolation from ordinary realtime calls.

use super::*;
use pretty_assertions::assert_eq;
use test_case::test_case;

const ENDPOINT_ENV: &str = "CODEX_VOICE_BACKEND_URL";
// Allow cold executable startup while keeping realtime RPC deadlines unchanged.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);

#[test_case(None; "disabled without host opt in")]
#[test_case(Some("https://example.com/live"); "disabled for external endpoint")]
#[tokio::test]
async fn voice_backend_start_requires_host_opt_in(endpoint: Option<&str>) -> Result<()> {
    let mut app = TestAppServer::builder()
        .with_env_overrides(&[(ENDPOINT_ENV, endpoint)])
        .build_initialized_with_timeout(STARTUP_TIMEOUT)
        .await?;
    let start = app
        .send_request(
            "thread/realtime/start",
            Some(json!({
                    "threadId": "not-loaded",
                    "outputModality": "audio",
                    "backendReasoningStatus": false,
                    "transport": {"type": "existingCall", "callId": "rtc_probe", "useVoiceBackendObserver": true}
            })),
        )
        .await?;
    let error = app
        .read_stream_until_error_message(RequestId::Integer(start))
        .await?;
    assert_eq!(error.error.code, -32600);
    assert!(error.error.message.starts_with("Voice Backend"));
    app.shutdown_gracefully().await?;
    Ok(())
}

#[test_case(None, "rtc_voice_backend"; "omitted version defaults to v3")]
#[test_case(Some(RealtimeConversationVersion::V3), "rtc_voice_backend"; "explicit v3")]
#[test_case(Some(RealtimeConversationVersion::V3), "live_u1_history"; "live with Desktop history")]
#[tokio::test]
async fn voice_backend_start_routes_only_its_call_and_preserves_ordinary_start(
    version: Option<RealtimeConversationVersion>,
    call_id: &str,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let ordinary =
        start_websocket_server_with_headers(vec![open_realtime_sideband_connection(vec![vec![]])])
            .await;
    let live = call_id.starts_with("live_");
    let voice_backend =
        start_websocket_server_with_headers(vec![open_realtime_sideband_connection(vec![vec![]])])
            .await;
    let endpoint = format!(
        "{}/voice/live",
        voice_backend.uri().replacen("ws://", "http://", 1)
    );
    let responses = create_mock_responses_server_sequence_unchecked(Vec::new()).await;
    let home = TempDir::new()?;
    create_config_toml_with_realtime_version(
        home.path(),
        &responses.uri(),
        ordinary.uri(),
        StartupContextConfig::Generated,
        RealtimeTestVersion::V1,
        RealtimeTestSandbox::ReadOnly,
    )?;
    let mut app = TestAppServer::builder()
        .with_codex_home(home.path())
        .with_env_overrides(&[(ENDPOINT_ENV, Some(endpoint.as_str()))])
        .build_initialized_with_timeout(STARTUP_TIMEOUT)
        .await?;
    login_with_api_key(&mut app, "sk-test-key").await?;
    let start_thread = app
        .send_thread_start_request_with_auto_env(ThreadStartParams::default())
        .await?;
    let thread: ThreadStartResponse = app.read_response(start_thread).await?;
    let params: ThreadRealtimeStartParams = serde_json::from_value(json!({
        "threadId": thread.thread.id,
        "outputModality": "audio",
        "backendReasoningStatus": true,
        "version": version,
        "voiceSessionId": "voice-backend-product-session",
        "transport": {"type": "existingCall", "callId": call_id, "useVoiceBackendObserver": true}
    }))?;
    let mut request_params = serde_json::to_value(&params)?;
    let history = json!([{"role": "user", "text": "Prior question"}, {"role": "assistant", "text": "Prior answer"}]);
    if live {
        request_params["initialItems"] = history.clone();
    }
    if version.is_none() {
        request_params
            .as_object_mut()
            .expect("serialized realtime start params must be an object")
            .remove("version");
    }
    let start = app
        .send_request("thread/realtime/start", Some(request_params))
        .await?;
    let _: ThreadRealtimeStartResponse = app.read_response(start).await?;
    let started: ThreadRealtimeStartedNotification =
        read_notification(&mut app, "thread/realtime/started").await?;
    assert_eq!(
        started,
        ThreadRealtimeStartedNotification {
            thread_id: thread.thread.id.clone(),
            realtime_session_id: Some(call_id.to_string()),
            version: RealtimeConversationVersion::V3,
        }
    );
    assert_eq!(
        voice_backend.single_handshake().uri(),
        format!("/voice/live/{call_id}")
    );
    assert_eq!(
        voice_backend
            .single_handshake()
            .header("openai-alpha")
            .as_deref(),
        Some("quicksilver=v2")
    );
    assert_eq!(
        voice_backend.single_handshake().header("thread-id"),
        Some(thread.thread.id.clone())
    );
    assert_eq!(
        voice_backend
            .single_handshake()
            .header("voice-session-id")
            .as_deref(),
        Some("voice-backend-product-session")
    );
    if live {
        let frame = timeout(
            Duration::from_secs(5),
            voice_backend.wait_for_request(/*connection_index*/ 0, /*request_index*/ 0),
        )
        .await?;
        assert_eq!(
            frame.body_json(),
            json!({"type":"session.history","items":history})
        );
    } else {
        assert!(
            voice_backend.single_connection().is_empty(),
            "attach must not reinitialize the existing TC session"
        );
    }
    assert!(ordinary.handshakes().is_empty());

    let stop = app
        .send_thread_realtime_stop_request(ThreadRealtimeStopParams {
            thread_id: thread.thread.id.clone(),
        })
        .await?;
    let _: ThreadRealtimeStopResponse = app.read_response(stop).await?;
    let _: ThreadRealtimeClosedNotification =
        read_notification(&mut app, "thread/realtime/closed").await?;

    let start = app
        .send_thread_realtime_start_request(ThreadRealtimeStartParams {
            transport: Some(ThreadRealtimeStartTransport::ExistingCall {
                call_id: "rtc_ordinary".to_string(),
                use_voice_backend_observer: false,
            }),
            ..params
        })
        .await?;
    let _: ThreadRealtimeStartResponse = app.read_response(start).await?;
    let started: ThreadRealtimeStartedNotification =
        read_notification(&mut app, "thread/realtime/started").await?;
    assert_eq!(
        started,
        ThreadRealtimeStartedNotification {
            thread_id: thread.thread.id.clone(),
            realtime_session_id: Some("rtc_ordinary".to_string()),
            version: version.unwrap_or(RealtimeConversationVersion::V1),
        }
    );
    let ordinary_path = if version.is_some() {
        "/v1/live/rtc_ordinary"
    } else {
        "/v1/realtime?intent=quicksilver&call_id=rtc_ordinary"
    };
    assert_eq!(ordinary.single_handshake().uri(), ordinary_path);
    assert_eq!(voice_backend.handshakes().len(), 1);
    assert!(
        responses
            .received_requests()
            .await
            .expect("request recording must be enabled")
            .iter()
            .all(|request| request.method != "POST"),
        "existing calls must not create another TC session"
    );
    app.shutdown_gracefully().await?;
    Ok(())
}

#[test_case(RealtimeConversationVersion::V1, "rtc_probe", Some("http://127.0.0.1:8131/live"); "preview v1")]
#[test_case(RealtimeConversationVersion::V2, "rtc_probe", Some("http://127.0.0.1:8131/live"); "preview v2")]
#[test_case(RealtimeConversationVersion::V2, "live_u1_probe", None; "hosted default v2")]
#[tokio::test]
async fn voice_backend_start_rejects_unsupported_versions(
    version: RealtimeConversationVersion,
    call_id: &str,
    endpoint: Option<&str>,
) -> Result<()> {
    let mut app = TestAppServer::builder()
        .with_env_overrides(&[(ENDPOINT_ENV, endpoint)])
        .build_initialized_with_timeout(STARTUP_TIMEOUT)
        .await?;
    let start = app
        .send_request(
            "thread/realtime/start",
            Some(json!({
                    "threadId": "not-loaded",
                    "outputModality": "audio",
                    "backendReasoningStatus": false,
                    "version": version,
                    "transport": {"type": "existingCall", "callId": call_id, "useVoiceBackendObserver": true}
            })),
        )
        .await?;
    assert_invalid_request(
        app.read_stream_until_error_message(RequestId::Integer(start))
            .await?,
        "Voice Backend requires realtime v3".to_string(),
    );
    app.shutdown_gracefully().await?;
    Ok(())
}
