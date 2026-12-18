#![cfg(test)]
//! Admission remains bound to the original turn, including while delivery is pending.

use super::*;
use crate::session::tests::HeldStepTask;
use crate::session::tests::finish_active_task;
use crate::session::tests::make_session_and_context_with_auth_and_config_and_rx;
use crate::session::tests::submit_steer_only;
use crate::state::TaskKind;
use codex_login::CodexAuth;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::protocol::TurnSettingsUpdate;
use codex_protocol::protocol::TurnSettingsUpdateOutcome;
use codex_protocol::turn_input::CyberFallbackProgress;
use codex_protocol::turn_input::CyberFallbackProgressSink;
use codex_protocol::turn_input::TurnInputSubmission;
use futures::FutureExt;
use pretty_assertions::assert_eq;
use std::pin::Pin;
use std::sync::Barrier;
use tokio::sync::Notify;

#[derive(Debug)]
struct NoProgress;

impl CyberFallbackProgressSink for NoProgress {
    fn send(
        &self,
        _progress: CyberFallbackProgress,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + '_>> {
        panic!("no notifications before the sampling loop selects a route")
    }
}

async fn fixture() -> (Arc<Session>, Arc<StepContext>, Admission) {
    let (session, turn, _events) = make_session_and_context_with_auth_and_config_and_rx(
        CodexAuth::create_dummy_chatgpt_auth_for_testing(),
        Vec::new(),
        |_| {},
    )
    .await;
    let admission = Admission {
        request: CyberFallbackRequest {
            mode: CyberFallbackMode::Auto,
            progress: Arc::new(NoProgress),
        },
        owner: session
            .services
            .model_client
            .auth_owner()
            .expect("test owner"),
        claimed: OnceLock::new(),
    };
    (session, StepContext::for_test(turn), admission)
}

#[tokio::test]
async fn gate_off_rejects_new_intent_and_a_late_activation() {
    let (session, step, admission) = fixture().await;
    let mut input = TurnInputRequest::new(TurnInput::UserInput {
        content: vec![ResolvedUserInput::text("hello".into())],
        client_id: None,
    });
    input.start.cyber_fallback = Some(admission.request.clone());
    assert!(Admission::capture(&session, &mut input).is_none());
    assert!(input.start.cyber_fallback.is_none());
    for decision in [Decision::Preview, Decision::Activate { announced: "other" }] {
        assert_eq!(
            admission.decide(&session, &step, decision).await,
            Err(Skip::GateDisabled)
        );
    }
    assert!(!is_retrying(&step.turn));
}

#[tokio::test]
async fn contributors_cannot_mark_a_request_or_change_the_retry_owner() {
    let (_session, _step, admission) = fixture().await;
    let mut metadata = Some(HashMap::from([
        (RETRY_MARKER.into(), "spoof".into()),
        ("ordinary".into(), "value".into()),
    ]));
    mark_request(
        /*route*/ None,
        /*owner*/ None,
        "source",
        /*programs*/ None,
        &mut metadata,
    )
    .unwrap();
    assert_eq!(
        metadata,
        Some(HashMap::from([("ordinary".into(), "value".into())]))
    );

    let route = RetryRoute {
        owner: admission.owner,
        model: "blue".into(),
    };
    let (_, _, other) = fixture().await;
    let mut rejected = |owner: Option<&AuthOwner>| {
        let error = mark_request(
            Some(&route),
            owner,
            "blue",
            Some(TARGET_PROGRAM.into()),
            &mut metadata,
        )
        .unwrap_err();
        assert!(!metadata.as_ref().unwrap().contains_key(RETRY_MARKER));
        error
    };
    for owner in [None, Some(&other.owner)] {
        assert!(matches!(
            rejected(owner).details(),
            CodexErrorDetails::TurnAborted
        ));
    }
    // Only the current owner reaches the disabled gate.
    assert!(matches!(
        rejected(Some(&route.owner)).details(),
        CodexErrorDetails::InvalidRequest(_)
    ));
}

#[tokio::test]
async fn only_one_consumer_can_claim_a_live_turn() {
    let (_session, step, admission) = fixture().await;
    step.turn.extension_data.insert(admission);
    let ready = Barrier::new(/*n*/ 2);
    std::thread::scope(|scope| {
        let claim = || {
            ready.wait();
            Admission::claim(&step).is_some()
        };
        let other = scope.spawn(claim);
        assert_ne!(claim(), other.join().unwrap());
    });
    assert!(Admission::claim(&step).is_none());
}

#[tokio::test]
async fn stop_and_steer_disarm_recovery_before_it_can_start() {
    let (_session, step, admission) = fixture().await;
    step.turn.extension_data.insert(admission);
    step.turn_cancellation.cancel();
    assert!(Admission::claim(&step).is_none());

    let (_session, step, admission) = fixture().await;
    step.turn.extension_data.insert(admission);
    assert_eq!(before_steer(&step.turn), Ok(()));
    assert!(Admission::claim(&step).is_none());
}

#[tokio::test]
async fn a_steer_cannot_join_an_active_retry_or_change_its_program() {
    let (_session, step, admission) = fixture().await;
    let original = step.turn.cyber_access_program;
    let owner = admission.owner.clone();
    step.turn.extension_data.insert(admission);
    step.turn.extension_data.insert(RetryRoute {
        owner: owner.clone(),
        model: "blue".into(),
    });
    assert_eq!(before_steer(&step.turn), Err(NotSubmittedReason::NotIdle));
    let route = step.turn.extension_data.get::<RetryRoute>().unwrap();
    assert_eq!((&route.owner, route.model.as_str()), (&owner, "blue"));
    assert_eq!(step.turn.cyber_access_program, original);
}

async fn running_turn() -> (Arc<Session>, Arc<StepContext>, Arc<Admission>, Arc<Notify>) {
    let (session, step, admission) = fixture().await;
    let finish = Arc::new(Notify::new());
    session
        .spawn_task(
            Arc::clone(&step.turn),
            Vec::new(),
            HeldStepTask {
                kind: TaskKind::Regular,
                finish: Arc::clone(&finish),
            },
        )
        .await;
    step.turn.extension_data.insert(admission);
    let claimed = Admission::claim(&step).unwrap();
    (session, step, claimed, finish)
}

#[tokio::test]
async fn cancelling_while_settings_wait_for_state_prevents_publication() {
    let (session, step, _claimed, finish) = running_turn().await;
    let update = session.apply_turn_settings(
        &step.turn.sub_id,
        TurnSettingsUpdate {
            environments: Some(Vec::new()),
            ..Default::default()
        },
    );
    tokio::pin!(update);
    {
        let _busy = session.state.lock().await;
        assert!(update.as_mut().now_or_never().is_none());
        let active = session.active_turn.try_lock().unwrap();
        let task = active.as_ref().unwrap().task().unwrap();
        task.cancellation_token.cancel();
    }
    assert_eq!(update.await, TurnSettingsUpdateOutcome::TargetUnavailable);
    finish.notify_one();
}

#[tokio::test]
async fn a_steer_waiting_for_persistence_cannot_join_a_finished_turn() {
    let (session, step, _claimed, finish) = running_turn().await;
    let boundary = session
        .code_mode_message_tasks
        .communication_boundary
        .acquire()
        .await
        .unwrap();
    let steer = submit_steer_only(
        &session,
        vec![ResolvedUserInput::text("more".into())],
        &step.turn.sub_id,
    );
    tokio::pin!(steer);
    assert!(steer.as_mut().now_or_never().is_none());
    assert!(step.turn.extension_data.get::<Admission>().is_some());
    assert!(session.active_turn.try_lock().is_ok());
    finish_active_task(&session, &finish).await;
    drop(boundary);
    assert_eq!(
        steer.await,
        TurnInputSubmission::NotSubmitted {
            reason: NotSubmittedReason::NoActiveTurn
        }
    );
}

#[test_case::test_case(false; "disarm a pending decision")]
#[test_case::test_case(true; "reject input during a retry")]
#[tokio::test]
async fn client_injection_checks_the_running_turn(retrying: bool) {
    let (session, step, claimed, finish) = running_turn().await;
    let recording = session.new_inject_items_context().await;
    let item = session.response_item_from_user_input(&[ResolvedUserInput::text("more".into())]);
    let inject = session.inject_client_response_items(vec![item], &recording);
    tokio::pin!(inject);
    {
        let _active = session.active_turn.lock().await;
        assert!(inject.as_mut().now_or_never().is_none());
        if retrying {
            step.turn.extension_data.insert(RetryRoute {
                owner: claimed.owner.clone(),
                model: "blue".into(),
            });
        }
    }
    let result = inject.await;
    let pending = session
        .input_queue
        .get_pending_input(&session.active_turn)
        .await;
    if retrying {
        assert!(matches!(
            result.unwrap_err().details(),
            CodexErrorDetails::InvalidRequest(_)
        ));
        assert!(pending.is_empty());
    } else {
        assert_eq!(result.unwrap(), 0);
        assert_eq!(pending.len(), 1);
        assert!(step.turn.extension_data.get::<Admission>().is_none());
    }
    finish.notify_one();
}
