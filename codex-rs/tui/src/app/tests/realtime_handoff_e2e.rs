//! Real Core-to-app-server-to-TUI handoff coverage without an audio device.

use super::*;
use crate::chatwidget::UserMessage;
use app_test_support::MockResponsesConfig;
use app_test_support::create_mock_responses_server_sequence_unchecked;
use codex_app_server_client::AppServerEvent;
use codex_app_server_protocol::ServerNotification;
use codex_login::AuthCredentialsStoreMode;
use codex_login::AuthKeyringBackendKind;
use codex_model_provider_info::ModelProviderInfo;
use core_test_support::responses;
use core_test_support::responses::WebSocketConnectionConfig;
use pretty_assertions::assert_eq;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use serde_json::json;
use std::time::Duration;
use tokio::time::timeout;
use wiremock::Mock;
use wiremock::ResponseTemplate;
use wiremock::matchers::header;
use wiremock::matchers::method;
use wiremock::matchers::path;

#[path = "voice_merge_tests.rs"]
mod voice_merge;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delegated_core_events_keep_private_output_hidden_and_deliver_final_speech() -> Result<()> {
    core_test_support::skip_if_no_network!(Ok(()));

    let mut commentary =
        responses::ev_assistant_message("private-commentary", "PRIVATE COMMENTARY");
    commentary["item"]["phase"] = json!("commentary");
    let mut final_answer = responses::ev_assistant_message(
        "public-final",
        "[ANALYSIS] is the marker you asked about.",
    );
    final_answer["item"]["phase"] = json!("final_answer");
    let model_server = create_mock_responses_server_sequence_unchecked(vec![
        responses::sse(vec![
            responses::ev_response_created("delegated-response"),
            responses::ev_reasoning_item("private-reasoning", &["PRIVATE REASONING"], &[]),
            commentary,
            final_answer,
            responses::ev_completed("delegated-response"),
        ]),
        responses::sse(vec![
            responses::ev_response_created("typed-response"),
            responses::ev_assistant_message("typed-final", "Typed answer stays visible."),
            responses::ev_completed("typed-response"),
        ]),
    ])
    .await;
    Mock::given(method("POST"))
        .and(path("/backend-api/codex/realtime/calls"))
        .and(header("authorization", "Bearer local-voice-token"))
        .and(|request: &wiremock::Request| {
            request.body_json::<serde_json::Value>().is_ok_and(|body| {
                let session = &body["session"];
                session["delegation"]["type"] == "client"
                    && session.get("model").is_none()
                    && session.pointer("/audio/output/voice").is_none()
            })
        })
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Location", "/v1/live/rtc_tui_handoff")
                .set_body_string("v=answer\r\n"),
        )
        .mount(&model_server)
        .await;
    let realtime_server =
        responses::start_websocket_server_with_headers(vec![WebSocketConnectionConfig {
            requests: vec![
                vec![
                    json!({
                        "type": "session.started",
                        "session": { "id": "sess_tui_handoff", "instructions": "backend prompt" }
                    }),
                    json!({
                        "type": "delegation.created",
                        "offset_ms": 100,
                        "item": {
                            "id": "delegation_tui",
                            "type": "delegation",
                            "target": "client",
                            "content": [{"type": "input_text", "text": "explain the marker"}]
                        }
                    }),
                ],
                vec![],
                vec![],
                vec![],
            ],
            response_headers: Vec::new(),
            accept_delay: None,
            close_after_requests: false,
        }])
        .await;

    let (mut app, mut app_events, mut ops) = make_test_app_with_channels().await;
    let codex_home = tempfile::tempdir()?;
    MockResponsesConfig::new(&model_server.uri())
        .with_root_config(&format!(
            "experimental_realtime_ws_base_url = {:?}",
            realtime_server.uri(),
        ))
        .with_extra_config(
            "[realtime]\nversion = \"v3\"\ntype = \"conversational\"\nvoice = \"cedar\"",
        )
        .write(codex_home.path())?;
    codex_login::login_with_api_key(
        codex_home.path(),
        "sk-test-key",
        AuthCredentialsStoreMode::File,
        AuthKeyringBackendKind::default(),
    )?;
    app.config.codex_home = codex_home.path().to_path_buf().abs();
    app.config.sqlite = codex_state::SqliteConfig::new_for_testing(codex_home.path().abs());
    app.config.cli_auth_credentials_store_mode = AuthCredentialsStoreMode::File;
    app.config.model = Some("mock-model".to_string());
    app.config.model_provider_id = codex_model_provider_info::OPENAI_PROVIDER_ID.to_string();
    app.config.model_provider =
        ModelProviderInfo::create_openai_provider(Some(format!("{}/v1", model_server.uri())));
    app.config.experimental_realtime_ws_base_url = Some(realtime_server.uri().to_string());

    let mut app_server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let started = app_server.start_thread(&app.config).await?;
    let thread_id = started.session.thread_id;
    app.enqueue_primary_thread_session(started.session, started.turns)
        .await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    while app_events.try_recv().is_ok() {}
    for event in [
        AppEvent::OpenRealtimeSettings,
        AppEvent::VoiceControl {
            thread_id: Some(thread_id),
            control: crate::app_event::VoiceControl::Toggle,
        },
    ] {
        Box::pin(app.handle_event(&mut tui, &mut app_server, event)).await?;
        assert_eq!(
            next_history_message(&mut app_events),
            "■ Sign in with ChatGPT to use voice chat."
        );
    }
    assert!(!app.chat_widget.has_active_view());
    assert!(!app.chat_widget.realtime_conversation_is_running());

    super::realtime_requests::use_local_voice_account(&mut app.config, &model_server.uri());
    crate::chatwidget::activate_voice_for_thread(&mut app.chat_widget, thread_id);
    while ops.try_recv().is_ok() {}
    let thread = app_server
        .thread_read(thread_id, /*include_turns*/ false)
        .await?;
    let call = app
        .realtime_call_client
        .create(
            &app.config,
            crate::realtime_call::CallBackend::Local,
            &thread,
            "v=offer\r\n".to_string(),
        )
        .await?;
    assert_eq!(String::from(call.answer_sdp), "v=answer\r\n");
    app_server
        .thread_realtime_start(
            thread_id,
            call.call_id,
            call.voice_session_id,
            /*is_live_ga*/ false,
        )
        .await?;
    // The sideband fixture sends its delegation after the first outbound request.
    app_server
        .thread_realtime_append_speech(thread_id, "fixture prompt".to_string())
        .await?;

    // Keep the real Core delegation running while another session is visible.
    let other = app_server.start_thread(&app.config).await?;
    let other_id = other.session.thread_id;
    app.replace_chat_widget_with_app_server_thread(
        &mut tui,
        other,
        super::super::session_lifecycle::ThreadAttachPresentation::Fresh,
        /*initial_user_message*/ None,
    )
    .await?;
    assert_eq!(app.voice_owner_thread_id(), Some(thread_id));
    assert_eq!(app.chat_widget.thread_id(), Some(other_id));

    let mut rendered = Vec::new();
    let speech = timeout(Duration::from_secs(15), async {
        loop {
            tokio::select! {
                event = app_server.next_event() => {
                    app.handle_backend_event(
                        &app_server,
                        event.expect("embedded app-server should stay connected"),
                    ).await;
                    app.drain_active_thread_events(&mut tui).await?;
                }
                event = app_events.recv() => {
                    let event = event.expect("TUI event stream should stay open");
                    if let AppEvent::InsertHistoryCell(cell) = &event {
                        rendered.extend(cell.display_lines(/*width*/ 80).into_iter().map(|line| line.to_string()));
                    }
                    app.handle_event(&mut tui, &mut app_server, event).await?;
                }
                op = ops.recv(), if !ops.is_closed() => {
                    let op = op.expect("TUI command stream should stay open");
                    if matches!(op, Op::RealtimeConversationSpeech { .. }) {
                        break Ok::<_, color_eyre::Report>(op);
                    }
                    app.handle_event(&mut tui, &mut app_server, AppEvent::CodexOp(op)).await?;
                }
            }
        }
    })
    .await??;
    assert!(
        matches!(&speech, Op::RealtimeConversationSpeech { text, .. } if text.as_str() == "[ANALYSIS] is the marker you asked about."),
        "unexpected speech: {speech:?}"
    );
    app.handle_event(&mut tui, &mut app_server, AppEvent::CodexOp(speech))
        .await?;
    assert_eq!(
        timeout(
            Duration::from_secs(5),
            realtime_server.wait_for_request(/*connection_index*/ 0, /*request_index*/ 1),
        )
        .await?
        .body_json(),
        json!({
            "type": "session.context.append",
            "content": [{
                "type": "input_text",
                "text": "[ANALYSIS] is the marker you asked about."
            }],
            "channel": "speakable"
        })
    );
    assert_eq!(app.chat_widget.thread_id(), Some(other_id));
    assert_eq!(app.voice_owner_thread_id(), Some(thread_id));
    app.select_agent_thread(&mut tui, &mut app_server, thread_id)
        .await?;
    assert!(app.chat_widget.realtime_conversation_is_running());
    let rendered = rendered.join("\n");
    assert!(!rendered.contains("PRIVATE REASONING"), "{rendered}");
    assert!(!rendered.contains("PRIVATE COMMENTARY"), "{rendered}");
    let area = Rect::new(
        /*x*/ 0, /*y*/ 0, /*width*/ 80, /*height*/ 24,
    );
    let mut buffer = Buffer::empty(area);
    app.chat_widget.render(area, &mut buffer);
    let visible = buffer
        .content()
        .iter()
        .map(ratatui::buffer::Cell::symbol)
        .collect::<String>();
    assert!(!visible.contains("PRIVATE REASONING"), "{visible}");
    assert!(!visible.contains("PRIVATE COMMENTARY"), "{visible}");
    assert!(
        ops.try_recv().is_err(),
        "a final answer must be sent only once"
    );

    // Replaying a still-live answer must not duplicate the caption that arrives later.
    app.chat_widget.handle_server_notification(
        ServerNotification::ThreadRealtimeTranscriptDone(
            codex_app_server_protocol::ThreadRealtimeTranscriptDoneNotification {
                thread_id: thread_id.to_string(),
                role: "assistant".into(),
                text: "[ANALYSIS] is the marker you asked about.".into(),
            },
        ),
        /*replay_kind*/ None,
    );
    while let Ok(event) = app_events.try_recv() {
        app.handle_event(&mut tui, &mut app_server, event).await?;
    }
    assert_eq!(
        app.transcript_cells
            .iter()
            .flat_map(|cell| cell.display_lines(/*width*/ 100))
            .filter(|line| line
                .to_string()
                .contains("[ANALYSIS] is the marker you asked about."))
            .count(),
        1,
    );

    // A typed request on the same live thread must follow the normal visible path.
    app.chat_widget
        .restore_user_message_to_composer(UserMessage::from("typed follow-up"));
    app.chat_widget
        .handle_key_event(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Enter,
            crossterm::event::KeyModifiers::NONE,
        ));
    let mut typed_rendered = Vec::new();
    timeout(Duration::from_secs(10), async {
        loop {
            tokio::select! {
                event = app_server.next_event() => {
                    let event = event.expect("embedded app-server should stay connected");
                    let completed = matches!(&event.event, AppServerEvent::ServerNotification(notification)
                        if matches!(notification.as_ref(), ServerNotification::TurnCompleted(_)));
                    app.handle_backend_event(&app_server, event).await;
                    app.drain_active_thread_events(&mut tui).await?;
                    if completed {
                        break Ok::<_, color_eyre::Report>(());
                    }
                }
                event = app_events.recv() => {
                    let event = event.expect("TUI event stream should stay open");
                    if let AppEvent::InsertHistoryCell(cell) = &event {
                        typed_rendered.extend(cell.display_lines(/*width*/ 80).into_iter().map(|line| line.to_string()));
                    }
                    app.handle_event(&mut tui, &mut app_server, event).await?;
                }
                op = ops.recv(), if !ops.is_closed() => {
                    let op = op.expect("TUI command stream should stay open");
                    assert!(!matches!(op, Op::RealtimeConversationSpeech { .. }), "typed answer must not be spoken");
                    app.handle_event(&mut tui, &mut app_server, AppEvent::CodexOp(op)).await?;
                }
            }
        }
    })
    .await??;
    while let Ok(event) = app_events.try_recv() {
        if let AppEvent::InsertHistoryCell(cell) = &event {
            typed_rendered.extend(
                cell.display_lines(/*width*/ 80)
                    .into_iter()
                    .map(|line| line.to_string()),
            );
        }
        app.handle_event(&mut tui, &mut app_server, event).await?;
    }
    assert!(
        typed_rendered
            .join("\n")
            .contains("Typed answer stays visible."),
        "typed final must appear in history: {typed_rendered:?}"
    );
    assert!(ops.try_recv().is_err(), "typed answer must not be spoken");
    realtime_server.shutdown().await;
    app_server.shutdown().await?;
    Ok(())
}
