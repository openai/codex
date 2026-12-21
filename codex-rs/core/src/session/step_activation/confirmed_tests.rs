#![cfg(test)]

//! Verify that committing a confirmed change preserves turn cancellation and atomic publication.

use super::*;
use crate::AgentConcurrencyLimit;
use crate::AgentExecutionGuard;
use crate::AgentRuntimeOwnership;
use crate::AgentTurnAdmission;
use crate::AgentTurnAdmissionRequest;
use crate::ThreadManager;
use crate::agent::host::AgentRuntimeServices;
use crate::session::tests::HeldStepTask;
use crate::session::tests::finish_active_task;
use crate::session::tests::make_session_and_context;
use crate::state::TaskKind;
use codex_login::CodexAuth;
use codex_protocol::error::Result as CodexResult;
use pretty_assertions::assert_eq;
use std::future::pending;
use std::task::Context;
use std::time::Duration;
use test_case::test_case;
use tokio::sync::Notify;

async fn held_turn(session: &Arc<Session>) -> (LiveTurn, Arc<Notify>) {
    let prepared = session
        .new_turn_with_default_settings("confirmed-settings".to_string(), Default::default())
        .await;
    let finish = Arc::new(Notify::new());
    let turn = Arc::clone(&prepared);
    session
        .spawn_task(
            prepared,
            Vec::new(),
            HeldStepTask {
                kind: TaskKind::Compact,
                finish: Arc::clone(&finish),
            },
        )
        .await;
    let target = session
        .live_turn_settings(&turn.sub_id)
        .await
        .expect("live task");
    (target, finish)
}

/// A confirmation waiting for session state must let cancellation access the
/// active turn and must not publish the cancelled change to this or later turns.
#[tokio::test]
async fn contended_confirmation_releases_the_active_turn_before_waiting() {
    let (session, _) = make_session_and_context().await;
    let session = Arc::new(session);
    let (target, finish) = held_turn(&session).await;
    let change = ProposedSettings {
        reasoning_effort: Some(ReasoningEffort::High),
        max_concurrent_subagents: None,
    };
    let cancellation = CancellationToken::new();
    let update =
        tokio::task::unconstrained(session.apply_live_settings(&target, &change, &cancellation));
    tokio::pin!(update);
    let selected = {
        let state = session.state.lock().await;
        let mut context = Context::from_waker(futures::task::noop_waker_ref());
        assert!(std::future::Future::poll(update.as_mut(), &mut context).is_pending());
        assert!(
            session.active_turn.try_lock().is_ok(),
            "active turn held while waiting for state"
        );
        cancellation.cancel();
        Arc::clone(&state.session_configuration.step_settings)
    };

    assert_eq!(
        update.await,
        Err("This proposal is no longer active.".to_string())
    );
    assert!(Arc::ptr_eq(
        &target.turn.next_step_settings.load(),
        &target.current
    ));
    assert!(Arc::ptr_eq(
        &session
            .state
            .lock()
            .await
            .session_configuration
            .step_settings,
        &selected
    ));
    finish_active_task(&session, &finish).await;
}

#[derive(Clone, Copy)]
enum StalledCall {
    Increase,
    RetryRead,
    Save,
}

impl AgentTurnAdmission for StalledCall {
    fn admit_turn(
        &self,
        _: AgentTurnAdmissionRequest,
    ) -> BoxFuture<'_, CodexResult<AgentExecutionGuard>> {
        Box::pin(async { Ok(AgentExecutionGuard::new(())) })
    }

    fn concurrency_limit(&self) -> Option<&dyn AgentConcurrencyLimit> {
        Some(self)
    }
}

impl AgentConcurrencyLimit for StalledCall {
    fn current(&self) -> BoxFuture<'_, CodexResult<Option<usize>>> {
        assert!(matches!(self, Self::RetryRead));
        Box::pin(pending())
    }

    fn last_known(&self) -> Option<usize> {
        Some(6)
    }

    fn can_increase(&self) -> bool {
        true
    }

    fn increase(&self, _: usize, _: NonZeroUsize) -> BoxFuture<'_, CodexResult<()>> {
        match self {
            Self::Increase => Box::pin(pending()),
            Self::RetryRead => panic!("a retry must not increase the limit again"),
            Self::Save => Box::pin(async { Ok(()) }),
        }
    }
}

impl ThreadSettingsPersistence for StalledCall {
    fn save(
        &self,
        _: Option<ReasoningEffort>,
        _: Option<NonZeroUsize>,
    ) -> BoxFuture<'_, CodexResult<()>> {
        assert!(matches!(self, Self::Save));
        Box::pin(pending())
    }
}

/// An unresponsive host must not indefinitely block other chats or shutdown.
/// A missing save receipt leaves the live update in place without claiming durability.
#[test_case(StalledCall::Increase; "increase")]
#[test_case(StalledCall::RetryRead; "save retry")]
#[test_case(StalledCall::Save; "save receipt")]
#[tokio::test]
async fn stalled_host_releases_the_commit_permit_and_publication(stall: StalledCall) {
    let (mut session, context) = make_session_and_context().await;
    let manager = ThreadManager::with_models_provider_for_tests(
        CodexAuth::from_api_key("dummy"),
        context.config.model_provider.clone(),
    );
    session.services.local_agent_runtime = manager.agent_control().runtime;
    let state = session.services.local_agent_runtime.upgrade().unwrap();
    let data = &session.services.thread_extension_data;
    data.insert(AgentRuntimeOwnership::Host);
    data.insert(Arc::new(stall) as Arc<dyn AgentTurnAdmission>);
    session.agent_runtime = AgentRuntimeServices::from_extensions(data).unwrap();
    let session = Arc::new(session);
    let (mut target, finish) = held_turn(&session).await;
    target.subagent_limit = Some(6);
    let requested = if matches!(stall, StalledCall::RetryRead) {
        6
    } else {
        16
    };
    let change = ProposedSettings {
        reasoning_effort: None,
        max_concurrent_subagents: NonZeroUsize::new(requested),
    };
    let cancellation = CancellationToken::new();
    tokio::time::pause();
    let commit = session.apply_confirmed_settings(
        &target,
        &change,
        Some(SettingsDestination::Thread(Arc::new(stall))),
        &cancellation,
    );
    tokio::pin!(commit);
    assert!(futures::poll!(&mut commit).is_pending());
    assert_eq!(state.settings_update.available_permits(), 0);
    assert!(!session.approval_publications.is_empty());
    tokio::time::advance(Duration::from_secs(30)).await;
    let std::task::Poll::Ready(result) = futures::poll!(&mut commit) else {
        panic!("a stalled host still blocks the settings permit and shutdown");
    };
    match stall {
        StalledCall::Increase | StalledCall::RetryRead => {
            assert!(result.is_err_and(|error| error.contains("timed out")));
        }
        StalledCall::Save => assert!(matches!(result, Ok(SettingsOutcome::SaveFailed))),
    }
    assert!(state.settings_update.try_acquire().is_ok());
    assert!(session.approval_publications.is_empty());
    finish_active_task(&session, &finish).await;
}
