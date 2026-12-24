//! Exercise lifecycle events and model-visible status during exec-server recovery.

use std::sync::Arc;
use std::time::Duration;

use assert_matches::assert_matches;
use codex_exec_server::Environment;
use codex_exec_server::EnvironmentConnectionState;
use codex_protocol::protocol::EnvironmentConnectionEvent;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use codex_protocol_test_support::ContentItemTestExt;
use futures::SinkExt;
use futures::StreamExt;
use pretty_assertions::assert_eq;
use serde_json::json;
use tokio::net::TcpListener;
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::accept_async;
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

use super::ConnectionEventStreams;
use super::EnvironmentAttachment;
use super::EnvironmentStatusMode;
use super::TurnEnvironment;
use super::TurnEnvironmentSnapshot;
use super::tests::read_websocket_json;
use crate::context::world_state::EnvironmentContextMode;
use crate::context::world_state::EnvironmentsState;
use crate::context::world_state::PreviousSectionState;
use crate::context::world_state::test_support::FragmentSectionTestExt;
use crate::session::step_context::StepContext;
use crate::session::tests::make_session_and_context;
use crate::tools::context::ToolCallSource;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::handlers::WaitForEnvironmentHandler;
use crate::tools::registry::ToolExecutor;

async fn wait_invocation(
    attachment: Arc<EnvironmentAttachment>,
    status_mode: EnvironmentStatusMode,
) -> ToolInvocation {
    let (session, mut turn) = make_session_and_context().await;
    let local = turn.initial_environments.local().unwrap();
    let mut selection = local.selection.clone();
    selection.environment_id = "remote".into();
    let remote = TurnEnvironment::from_attachment(
        selection,
        local.config_origin,
        attachment,
        /*shell*/ None,
    );
    turn.initial_environments = TurnEnvironmentSnapshot::from_ready([remote]);
    turn.initial_environments.status_mode = status_mode;
    let turn = Arc::new(turn);
    ToolInvocation {
        session: session.into(),
        step_context: StepContext::for_test(Arc::clone(&turn)),
        cancellation_token: CancellationToken::new(),
        tracker: Default::default(),
        call_id: "wait".into(),
        tool_name: WaitForEnvironmentHandler::default().tool_name(),
        source: ToolCallSource::Direct,
        payload: ToolPayload::Function {
            arguments: json!({"environment_id": "remote"}).to_string(),
        },
        native_call: None,
        environments: Default::default(),
    }
}

// Keep paused time from advancing during socket I/O; only the test advances it.
fn freeze_clock() -> std::sync::mpsc::Sender<()> {
    tokio::time::pause();
    let (guard, dropped) = std::sync::mpsc::channel();
    tokio::task::spawn_blocking(move || {
        let _ = dropped.recv();
    });
    guard
}

async fn initialize(
    socket: &mut WebSocketStream<TcpStream>,
    resume_session_id: Option<&str>,
    result: Result<(), i64>,
) {
    let request = read_websocket_json(socket).await;
    assert_eq!(request["method"], "initialize");
    assert_eq!(
        request["params"]["resumeSessionId"],
        json!(resume_session_id)
    );
    let response = match result {
        Ok(()) => json!({"id": request["id"], "result": {"sessionId": "session"}}),
        Err(code) => json!({"id": request["id"], "error": {
            "code": code, "message": "cannot resume"
        }}),
    };
    socket
        .send(Message::Text(response.to_string().into()))
        .await
        .unwrap();
    if result.is_ok() {
        assert_eq!(read_websocket_json(socket).await["method"], "initialized");
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Recovery {
    Succeeds,
    Rejected,
    TimesOut,
}

#[test_case::test_case(0, Recovery::Succeeds, EnvironmentStatusMode::OnUse; "fast")]
#[test_case::test_case(3, Recovery::Succeeds, EnvironmentStatusMode::OnUse; "near_deadline")]
#[test_case::test_case(0, Recovery::TimesOut, EnvironmentStatusMode::OnUse; "retry_exhaustion")]
#[test_case::test_case(0, Recovery::Rejected, EnvironmentStatusMode::OnUse; "nonretryable_failure")]
#[test_case::test_case(0, Recovery::Succeeds, EnvironmentStatusMode::Inline; "inline_recovery")]
#[test_case::test_case(0, Recovery::Rejected, EnvironmentStatusMode::Inline; "inline_failure")]
#[tokio::test]
async fn lifecycle_waits_for_recovery(
    retries: usize,
    recovery: Recovery,
    status_mode: EnvironmentStatusMode,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let environment = Arc::new(
        Environment::create_for_tests(Some(format!("ws://{}", listener.local_addr().unwrap())))
            .unwrap(),
    );
    let (attachment, _detach_on_drop, events) =
        EnvironmentAttachment::new("remote", Arc::clone(&environment));
    let wait = wait_invocation(Arc::clone(&attachment), status_mode).await;
    let clock = freeze_clock();
    // Keep the same admitted step across the outage, just as a model sampling request does.
    let mut previous = None;
    let mut assert_model_status = async |status: &str| {
        let state = EnvironmentsState::from_turn_context_with_environments(
            &wait.step_context.turn,
            &wait.step_context.environments,
            /*current_date*/ None,
            /*mapping*/ None,
            EnvironmentContextMode::Inline,
        )
        .await
        .unwrap();
        let (snapshot, update) = state.render_fragment_diff(
            previous
                .as_ref()
                .map_or(PreviousSectionState::Absent, PreviousSectionState::Known),
        );
        if status_mode == EnvironmentStatusMode::Inline || previous.is_none() {
            let xml = update.expect("environment context").render().expect_text();
            if status_mode == EnvironmentStatusMode::Inline && status != "ready" {
                assert!(xml.contains(&format!("<status>{status}</status>")), "{xml}");
            } else {
                assert!(!xml.contains("<status>"), "{xml}");
            }
        } else {
            assert!(
                update.is_none(),
                "reannounced the remote when status became {status}"
            );
        }
        previous = snapshot;
        let result = WaitForEnvironmentHandler::default()
            .handle(wait.clone())
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&result.log_output()).unwrap(),
            json!({"environment_id": "remote", "status": status})
        );
    };
    let received = events.expect("remote connection events");
    let mut raw = environment.subscribe_connection_state().unwrap();
    let (disconnect, disconnected) = oneshot::channel();
    let (resume, resumed) = oneshot::channel();
    let (ready, ready_rx) = oneshot::channel();
    let (retrying, mut retried) = mpsc::unbounded_channel();
    let (response_sent, response_rx) = oneshot::channel();
    let (finish, finished) = oneshot::channel();
    let server = AbortOnDropHandle::new(tokio::spawn(async move {
        let mut socket = accept_async(listener.accept().await.unwrap().0)
            .await
            .unwrap();
        initialize(&mut socket, /*resume_session_id*/ None, Ok(())).await;
        disconnected.await.unwrap();
        socket.close(None).await.unwrap();
        for _ in 0..retries {
            let mut socket = accept_async(listener.accept().await.unwrap().0)
                .await
                .unwrap();
            initialize(&mut socket, Some("session"), Err(-32010)).await;
            // Wait for the client to process the rejection before advancing time.
            while let Some(Ok(message)) = socket.next().await {
                if matches!(message, Message::Close(_)) {
                    break;
                }
            }
            retrying.send(()).unwrap();
        }
        let mut socket = accept_async(listener.accept().await.unwrap().0)
            .await
            .unwrap();
        ready.send(()).unwrap();
        resumed.await.unwrap();
        let result = match recovery {
            Recovery::Succeeds => Ok(()),
            Recovery::Rejected => Err(-32000),
            Recovery::TimesOut => Err(-32010),
        };
        initialize(&mut socket, Some("session"), result).await;
        let _ = response_sent.send(());
        finished.await.unwrap();
    }));
    environment.wait_until_ready().await.unwrap();
    assert!(matches!(
        received.recv().await.unwrap().msg,
        EventMsg::EnvironmentConnected(_)
    ));
    raw.borrow_and_update();
    assert_model_status("ready").await;
    let disconnected_at = tokio::time::Instant::now();
    disconnect.send(()).unwrap();
    for _ in 0..retries {
        retried.recv().await.unwrap();
        assert_eq!(
            *raw.borrow_and_update(),
            EnvironmentConnectionState::Recovering
        );
        assert!(received.try_recv().is_err());
        tokio::time::advance(Duration::from_secs(8)).await;
    }
    ready_rx.await.unwrap();
    assert_eq!(
        disconnected_at.elapsed(),
        Duration::from_secs(8 * retries as u64)
    );
    raw.wait_for(|state| *state == EnvironmentConnectionState::Recovering)
        .await
        .unwrap();
    assert_eq!(
        *raw.borrow_and_update(),
        EnvironmentConnectionState::Recovering
    );
    assert!(received.try_recv().is_err());
    assert_model_status("reconnecting").await;
    resume.send(()).unwrap();
    if recovery == Recovery::TimesOut {
        response_rx.await.unwrap();
        assert!(received.try_recv().is_err());
        // Socket setup is complete. Let Tokio advance through the client's
        // retry timers until it exhausts its recovery budget.
        drop(clock);
    }
    let event = received.recv().await.unwrap().msg;
    match recovery {
        Recovery::Succeeds => {
            assert!(matches!(event, EventMsg::EnvironmentConnected(_)));
            assert_model_status("ready").await;
        }
        Recovery::Rejected | Recovery::TimesOut => {
            assert!(matches!(event, EventMsg::EnvironmentDisconnected(_)));
            assert_model_status("offline").await;
            assert_eq!(
                *raw.borrow_and_update(),
                EnvironmentConnectionState::Disconnected
            );
        }
    }
    assert!(received.try_recv().is_err());
    drop(wait);
    drop(attachment);
    assert!(
        received.recv().await.is_err(),
        "dropping the attachment should stop its listener"
    );
    finish.send(()).unwrap();
    server.await.unwrap();
}

/// Reselecting an executor must discard events still queued for its previous attachment.
#[tokio::test(flavor = "current_thread")]
async fn reselection_discards_buffered_connection_events() {
    let (tx_event, received) = async_channel::unbounded();
    let streams = ConnectionEventStreams::new(tx_event);
    let remote = EnvironmentConnectionEvent {
        environment_id: "remote".to_owned(),
    };
    let connected = Event {
        id: String::new(),
        msg: EventMsg::EnvironmentConnected(remote.clone()),
    };

    // Queue both attachments' events before yielding to the forwarder.
    let detached = CancellationToken::new();
    let (old_tx, old_events) = async_channel::unbounded();
    streams.add(Some(old_events), &detached);
    old_tx.try_send(connected.clone()).unwrap();
    old_tx
        .try_send(Event {
            id: String::new(),
            msg: EventMsg::EnvironmentDisconnected(remote.clone()),
        })
        .unwrap();
    detached.cancel();
    drop(old_tx);

    let (new_tx, new_events) = async_channel::unbounded();
    streams.add(Some(new_events), &CancellationToken::new());
    new_tx.try_send(connected).unwrap();
    drop(new_tx);
    streams.streams.close();

    let messages = received.map(|event| event.msg).collect::<Vec<_>>().await;
    assert_matches!(messages.as_slice(), [EventMsg::EnvironmentConnected(event)] if event == &remote);
}
