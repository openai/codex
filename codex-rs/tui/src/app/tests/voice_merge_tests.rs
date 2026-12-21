//! Exercise the TUI and embedded Core against loopback signaling, observer and Responses fixtures.

use super::super::*;
use crate::realtime_call::CallBackend;
use crate::realtime_call::LiveCall;
use codex_app_server_client::AppServerEvent;
use codex_app_server_protocol::ServerNotification;
use codex_features::Feature;
use codex_model_provider_info::ModelProviderInfo;
use core_test_support::responses;
use futures::SinkExt;
use futures::StreamExt;
use pretty_assertions::assert_eq;
use serde_json::json;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::time::timeout;
use tokio_tungstenite::accept_hdr_async;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::Request;
use tokio_tungstenite::tungstenite::handshake::server::Response;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::ResponseTemplate;
use wiremock::matchers::header;
use wiremock::matchers::method;
use wiremock::matchers::path;

const PROBE: &str = "CODEX_TEST_LOCAL_VOICE_SIGNALING";
const ASK: &str = "Read the verification file";
const CALL: &str = "live_local_voice";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_voice_merge_delegation() -> Result<()> {
    core_test_support::skip_if_no_network!(Ok(()));
    if let Ok(url) = std::env::var(PROBE) {
        return Box::pin(run_tui(&url)).await;
    }

    let gateway = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/realtime/v1/voice/connections"))
        .and(header("authorization", "Bearer local-voice-token"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "call_id": CALL, "transport":{"type":"webrtc","sdp":"v=answer\r\n"}
        })))
        .up_to_n_times(1)
        .mount(&gateway)
        .await;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/v1/live", listener.local_addr()?);
    // Keep the loopback observer URL scoped to the child process.
    let child_home = tempfile::tempdir()?;
    let mut child = tokio::process::Command::new(std::env::current_exe()?);
    child
        .args([
            "--exact",
            "app::tests::realtime_handoff_e2e::voice_merge::local_voice_merge_delegation",
            "--nocapture",
        ])
        .env(PROBE, gateway.uri())
        .env("CODEX_HOME", child_home.path())
        .env("CODEX_VOICE_BACKEND_URL", url)
        .kill_on_drop(true);
    for (name, _) in app_test_support::CLEARED_OPENAI_AUTH_ENV {
        child.env_remove(name);
    }
    let serve = async {
        {
            let (stream, _) = listener.accept().await?;
            let calls = gateway.received_requests().await.unwrap();
            let call = calls
                .iter()
                .find(|r| r.url.path().ends_with("/voice/connections"))
                .unwrap();
            assert_eq!(
                call.body_json::<serde_json::Value>()?,
                json!({
                    "app":{"product":"codex","model":"gpt-live-1.1-codex","execution_variant":"local","thread_id":call.headers["thread-id"].to_str()?},
                    "transport":{"type":"webrtc","sdp":"v=offer\r\n"}
                })
            );
            let result = accept_hdr_async(stream, |req: &Request, response: Response| {
                assert_eq!(req.uri(), "/v1/live/live_local_voice");
                let headers = req.headers();
                assert!(headers["authorization"] == "Bearer local-voice-token");
                assert_eq!(headers["chatgpt-account-id"], "local-voice-account");
                assert_eq!(headers["openai-alpha"], "quicksilver=v2");
                assert_eq!(
                    headers["voice-session-id"],
                    call.headers["voice-session-id"]
                );
                assert_eq!(headers["x-session-id"], CALL);
                assert_eq!(headers["thread-id"], call.headers["thread-id"]);
                Ok(response)
            })
            .await;
            let mut socket = result?;
            let first = socket.next().await.unwrap()?.into_text()?;
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&first)?,
                json!({"type":"session.history","items":[]})
            );
            for event in [
                json!({"type":"session.started","session":{"id":CALL,"instructions":"fixture"}}),
                json!({"type":"input_transcript.added","item":{"text":ASK}}),
                json!({"type":"turn.done","turn":{"role":"user","transcript":ASK}}),
                json!({"type":"delegation.created","offset_ms":100,"item":{
                    "id":"delegation_local","type":"delegation","target":"client",
                    "content":[{"type":"input_text","text":ASK}]
                }}),
            ] {
                socket.send(Message::Text(event.to_string().into())).await?;
            }
            let mut speech = 0;
            while let Some(message) = socket.next().await {
                match message? {
                    Message::Text(text) => {
                        let body: serde_json::Value = serde_json::from_str(&text)?;
                        assert_eq!(body["type"], "session.context.append");
                        assert_eq!(body["channel"], "speakable");
                        assert!(
                            body["content"][0]["text"]
                                .as_str()
                                .unwrap()
                                .starts_with("verified-")
                        );
                        speech += 1;
                        let answer = &body["content"][0]["text"];
                        for caption in [
                            json!({"type":"output_transcript.added","item":{"text":answer}}),
                            json!({"type":"turn.done","turn":{"role":"assistant","transcript":answer}}),
                        ] {
                            socket
                                .send(Message::Text(caption.to_string().into()))
                                .await?;
                        }
                    }
                    Message::Close(_) => {
                        assert_eq!(speech, 1);
                        let _ = socket.flush().await;
                        return Ok::<_, color_eyre::Report>(());
                    }
                    _ => {}
                }
            }
        }
        panic!("Core did not close the observer");
    };
    let run = async {
        let status = child.status().await?;
        color_eyre::eyre::ensure!(status.success(), "TUI subprocess failed");
        Ok::<_, color_eyre::Report>(())
    };
    timeout(Duration::from_secs(65), async {
        tokio::try_join!(run, serve)
    })
    .await??;
    let requests = gateway.received_requests().await.unwrap();
    assert_eq!(
        requests
            .iter()
            .filter(|req| req.url.path() == "/realtime/v1/voice/connections")
            .count(),
        1
    );
    assert!(
        !requests
            .iter()
            .any(|req| req.url.path().ends_with("/realtime/calls"))
    );
    Ok(())
}

async fn run_tui(gateway: &str) -> Result<()> {
    let home = tempfile::tempdir()?;
    let marker = format!("verified-{}", uuid::Uuid::new_v4());
    let workspace = tempfile::tempdir()?;
    let file = workspace.path().join("verification.txt");
    std::fs::write(&file, &marker)?;
    let read_command = if cfg!(windows) {
        "Get-Content -Raw verification.txt"
    } else {
        "/bin/cat verification.txt"
    };
    let model = MockServer::start().await;
    // Keep the built-in OpenAI provider, with inference directed to the SSE fixture.
    Mock::given(method("GET"))
        .and(path("/v1/responses"))
        .respond_with(ResponseTemplate::new(426))
        .mount(&model)
        .await;
    let read = responses::mount_sse_once(
        &model,
        responses::sse(vec![
            responses::ev_response_created("read"),
            responses::ev_function_call(
                "read-file",
                "exec_command",
                &json!({
                    "cmd": read_command,
                    "workdir": workspace.path(),
                    "login": false,
                    "yield_time_ms": 10000
                })
                .to_string(),
            ),
            responses::ev_completed("read"),
        ]),
    )
    .await;
    let answer = responses::mount_sse_once(
        &model,
        responses::sse(vec![
            responses::ev_response_created("answer"),
            responses::ev_assistant_message("final", &marker),
            responses::ev_completed("answer"),
        ]),
    )
    .await;
    std::fs::write(
        home.path().join("config.toml"),
        format!(
            r#"
model = "mock-model"
approval_policy = "on-request"
sandbox_mode = "read-only"
cli_auth_credentials_store = "file"
chatgpt_base_url = "{gateway}/backend-api"
openai_base_url = "{}/v1"
[features]
unified_exec = true
realtime_frames_local = true
enable_request_compression = false
[realtime]
version = "v3"
type = "conversational"
"#,
            model.uri()
        ),
    )?;
    let (mut app, mut events, mut ops) = make_test_app_with_channels().await;
    app.config.features.enable(Feature::RealtimeFramesLocal)?;
    app.config.ephemeral = false;
    app.config.cwd = workspace.path().to_path_buf().abs();
    app.config.features.enable(Feature::UnifiedExec)?;
    app.config.codex_home = home.path().to_path_buf().abs();
    app.config.sqlite = codex_state::SqliteConfig::new_for_testing(home.path().abs());
    app.config.model = Some("mock-model".to_string());
    app.config.model_provider_id = codex_model_provider_info::OPENAI_PROVIDER_ID.to_string();
    app.config.model_provider =
        ModelProviderInfo::create_openai_provider(Some(format!("{}/v1", model.uri())));
    super::super::realtime_requests::use_local_voice_account(&mut app.config, gateway);
    let paths = codex_arg0::Arg0DispatchPaths {
        #[cfg(target_os = "linux")]
        codex_linux_sandbox_exe: Some(core_test_support::find_codex_linux_sandbox_exe()?),
        ..Default::default()
    };
    let mut server = Box::pin(crate::start_embedded_app_server_for_test(
        &app.config,
        paths,
    ))
    .await?;
    let started = server.start_thread(&app.config).await?;
    let id = started.session.thread_id;
    app.enqueue_primary_thread_session(started.session, started.turns)
        .await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let attempt_id = 1;
    crate::chatwidget::start_voice_attempt_for_test(&mut app.chat_widget, id, attempt_id);
    while ops.try_recv().is_ok() {}
    let thread = server.thread_read(id, /*include_turns*/ false).await?;
    assert!(LiveCall::for_thread(&app.config, &server, &thread, || false).is_none());
    // A resumed thread's coding provider can differ from the current configuration.
    let mut resumed = thread.clone();
    resumed.model_provider = "custom".into();
    let mut custom = app.config.clone();
    custom.model_provider_id = "custom".into();
    assert!(LiveCall::for_thread(&app.config, &server, &resumed, || true).is_some());
    assert!(LiveCall::for_thread(&custom, &server, &thread, || true).is_some());
    assert!(LiveCall::for_thread(&custom, &server, &resumed, || true).is_some());
    assert!(LiveCall::for_thread(&custom, &server, &resumed, || false).is_none());
    let mut mismatched = app.config.clone();
    mismatched.chatgpt_base_url = "https://chatgpt.com/backend-api".to_string();
    assert!(LiveCall::for_thread(&mismatched, &server, &thread, || true).is_none());
    // A ChatGPT token without an account ID cannot attach. Only the valid call below
    // may reach the gateway, which checks the total number of POSTs.
    let no_account_home = tempfile::tempdir()?;
    let mut no_account = app.config.clone();
    no_account.codex_home = no_account_home.path().to_path_buf().abs();
    app_test_support::write_chatgpt_auth(
        &no_account.codex_home,
        app_test_support::ChatGptAuthFixture::new("no-account-token"),
        no_account.cli_auth_credentials_store_mode,
    )
    .expect("write ChatGPT login without an account ID");
    let live = LiveCall::for_thread(&no_account, &server, &thread, || true).unwrap();
    let error = crate::realtime_call::Client::default()
        .create(
            &no_account,
            CallBackend::LocalLive(live),
            &thread,
            "v=offer\r\n".into(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "Sign in with ChatGPT to use voice chat.");

    let live_call = LiveCall::for_thread(&app.config, &server, &thread, || true);
    let backend = CallBackend::LocalLive(live_call.expect("gate enables embedded voice"));
    let call = app
        .realtime_call_client
        .create(&app.config, backend, &thread, "v=offer\r\n".into())
        .await?;
    assert_eq!(String::from(call.answer_sdp.clone()), "v=answer\r\n");
    app.handle_event(
        &mut tui,
        &mut server,
        AppEvent::RealtimeCallCreated {
            thread_id: id,
            attempt_id,
            result: Ok(call),
        },
    )
    .await?;
    // Simulate only the media connection. Core still has to attach the observer.
    app.handle_event(
        &mut tui,
        &mut server,
        AppEvent::RealtimeWebrtcConnected {
            thread_id: id,
            attempt_id,
            result: Ok(()),
        },
    )
    .await?;
    let mut sent = false;
    timeout(Duration::from_secs(30), async {
        loop {
            tokio::select! {
                event = server.next_event() => {
                    let event = event.unwrap();
                    // Windows can require approval even for a read when no sandbox is available.
                    if let AppServerEvent::ServerRequest(request) = &event.event
                        && let ServerRequest::CommandExecutionRequestApproval { request_id, params } =
                            request.as_ref()
                    {
                        assert_eq!(params.thread_id, id.to_string());
                        assert_eq!(params.item_id, "read-file");
                        let command = crate::exec_command::split_command_string(
                            params.command.as_deref().expect("file read command"),
                        );
                        assert_eq!(
                            crate::exec_command::strip_bash_lc_and_escape(&command),
                            read_command
                        );
                        server
                            .resolve_server_request(request_id.clone(), json!({"decision": "accept"}))
                            .await?;
                        continue;
                    }
                    let closed = matches!(&event.event, AppServerEvent::ServerNotification(n)
                        if matches!(n.as_ref(), ServerNotification::ThreadRealtimeClosed(_)));
                    let caption = matches!(&event.event, AppServerEvent::ServerNotification(n)
                        if matches!(n.as_ref(), ServerNotification::ThreadRealtimeTranscriptDone(done)
                            if done.role == "assistant" && done.text == marker));
                    app.handle_backend_event(&server, event).await;
                    app.drain_active_thread_events(&mut tui).await?;
                    if caption {
                        assert!(sent);
                        app.chat_widget.stop_realtime_conversation();
                    }
                    if closed {
                        break;
                    }
                }
                event = events.recv() => {
                    app.handle_event(&mut tui, &mut server, event.unwrap()).await?;
                }
                op = ops.recv() => {
                    let op = op.unwrap();
                    let speak = matches!(&op, Op::RealtimeConversationSpeech {text, ..} if text.as_str() == marker);
                    app.handle_event(&mut tui, &mut server, AppEvent::CodexOp(op)).await?;
                    if speak {
                        assert!(!sent);
                        sent = true;
                    }
                }
            }
        }
        Ok::<_, color_eyre::Report>(())
    }).await??;
    assert!(sent);
    let captured = [read.requests(), answer.requests()].concat();
    assert_eq!(captured.len(), 2);
    assert!(captured[0].body_contains_text(ASK));
    assert!(!captured[0].body_contains_text(&marker));
    let output = captured[1].function_call_output_text("read-file").unwrap();
    assert!(
        output.contains(&marker),
        "verification read failed: {output}"
    );
    server.shutdown().await?;
    Ok(())
}
