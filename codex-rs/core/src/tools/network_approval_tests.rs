use super::*;
use crate::sandboxing::SandboxPermissions;
use codex_direct_tool_timing::ToolBatchTiming;
use codex_network_proxy::BlockedRequestArgs;
use codex_protocol::models::PermissionProfile;
use codex_protocol::permissions::NetworkSandboxPolicy;
use codex_protocol::protocol::AskForApproval;
use codex_utils_critical_path::CriticalPath;
use codex_utils_path_uri::PathUri;
use core_test_support::PathBufExt;
use core_test_support::test_path_buf;
use futures::poll;
use pretty_assertions::assert_eq;
use std::future::poll_fn;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::task::Context;
use std::task::Poll;
use std::task::Wake;
use std::task::Waker;
use std::time::Duration;
use std::time::Instant;
use test_case::test_case;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

enum ExecutionCancellationTiming {
    PendingReview,
    AcceptedReview,
    TurnFinished,
}

/// Observes queue handoffs before a blocked request is polled again.
#[derive(Default)]
struct WakeCount(AtomicUsize);

impl Wake for WakeCount {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

#[test_case(ExecutionCancellationTiming::PendingReview; "pending_review")]
#[test_case(ExecutionCancellationTiming::AcceptedReview; "accepted_review")]
#[test_case(ExecutionCancellationTiming::TurnFinished; "turn_finishes_during_review")]
#[tokio::test]
async fn execution_cancellation_respects_network_approval_boundary(
    timing: ExecutionCancellationTiming,
) {
    use crate::session::tests::make_session_and_context_with_rx;
    use crate::tasks::SessionTask;

    struct PendingTask(CancellationToken);
    impl SessionTask for PendingTask {
        fn kind(&self) -> crate::state::TaskKind {
            crate::state::TaskKind::Regular
        }

        fn span_name(&self) -> &'static str {
            "network_approval_test"
        }

        async fn run(
            self: Arc<Self>,
            _session: Arc<Session>,
            _ctx: Arc<crate::session::turn_context::TurnContext>,
            _input: Vec<crate::session::TurnInput>,
            cancellation_token: CancellationToken,
        ) -> crate::tasks::SessionTaskResult {
            tokio::select! {
                () = self.0.cancelled() => {}
                () = cancellation_token.cancelled() => {}
            }
            Ok(None)
        }
    }

    let (session, _, events) = make_session_and_context_with_rx().await;
    let (mut turn, _) = session
        .new_turn_with_sub_id(
            "active-turn".to_string(),
            crate::session::SessionSettingsUpdate {
                step_settings: crate::session::step_settings::StepSettingsUpdate {
                    approval_policy: Some(AskForApproval::OnRequest),
                    approvals_reviewer: Some(codex_config::types::ApprovalsReviewer::User),
                    ..Default::default()
                },
                ..Default::default()
            },
            crate::session::turn_context::NewTurnContextOptions::default(),
        )
        .await
        .unwrap();
    Arc::make_mut(&mut Arc::get_mut(&mut turn).expect("unique test turn").config)
        .features
        .enable(Feature::CriticalPathTiming)
        .unwrap();
    let finish_turn = CancellationToken::new();
    session
        .start_task(
            Arc::clone(&turn),
            Vec::new(),
            PendingTask(finish_turn.clone()),
        )
        .await;
    let service = &session.services.network_approval;
    let (_execution_1, _) = register_call_with_default_shell_trigger(service, "execution-1").await;
    let request = NetworkPolicyRequest {
        protocol: NetworkProtocol::Http,
        host: "example.com".to_string(),
        port: 80,
        environment_id: Some("local".to_string()),
        execution_id: Some("execution-1".to_string()),
        client_addr: None,
        method: None,
        command: None,
        exec_policy_hint: None,
        disconnect: None,
        cancellation: None,
    };
    let decision = service.handle_inline_policy_request(Arc::clone(&session), request.clone());
    tokio::pin!(decision);
    let approval = timeout(Duration::from_secs(5), async {
        loop {
            tokio::select! {
                result = &mut decision => panic!("expected pending approval, got {result:?}"),
                event = events.recv() => {
                    if let EventMsg::ExecApprovalRequest(approval) = event.unwrap().msg {
                        break approval;
                    }
                }
            }
        }
    })
    .await
    .unwrap();
    let key =
        HostApprovalKey::from_request(&request, NetworkApprovalProtocol::Http, "local".to_string());
    let mut queued = None;
    let mut _queued_registration = None;
    let expected_decision = match timing {
        ExecutionCancellationTiming::TurnFinished => {
            finish_turn.cancel();
            assert_eq!(
                timeout(Duration::from_secs(5), decision)
                    .await
                    .expect("turn completion should release the waiting process"),
                NetworkDecision::deny("not_allowed"),
            );
            assert!(!*session.subscribe_elicitation_pause_state().borrow());
            return;
        }
        ExecutionCancellationTiming::PendingReview => {
            service.record_call_outcome("execution-1", "original execution denial".to_string());
            NetworkDecision::deny("not_allowed")
        }
        ExecutionCancellationTiming::AcceptedReview => {
            let started = Instant::now();
            let timing = turn
                .turn_timing_state
                .direct_tool_timings
                .start_turn_direct_call(
                    "execution-2",
                    &turn.sub_id,
                    ToolBatchTiming::default(),
                    started,
                    Some(CriticalPath::default()),
                );
            let (registration, _) =
                register_call_with_default_shell_trigger(service, "execution-2").await;
            _queued_registration = Some(registration);
            let mut waiter = Box::pin(service.handle_inline_policy_request(
                Arc::clone(&session),
                NetworkPolicyRequest {
                    execution_id: Some("execution-2".to_string()),
                    ..request.clone()
                },
            ));
            let queue = Arc::downgrade(
                &service
                    .pending_host_approvals
                    .lock()
                    .unwrap()
                    .manual_prompts[&key],
            );
            let initial_owners = queue.strong_count();
            // The reviewer runs in a separate task. Drive the request until it holds a
            // reference to the prompt queue, while the first execution still owns its permit.
            timeout(
                Duration::from_secs(5),
                poll_fn(|cx| {
                    assert!(waiter.as_mut().poll(cx).is_pending());
                    if queue.strong_count() > initial_owners {
                        Poll::Ready(())
                    } else {
                        Poll::Pending
                    }
                }),
            )
            .await
            .expect("second execution joins the prompt queue");
            let wakes = Arc::new(WakeCount::default());
            {
                let waker = Waker::from(Arc::clone(&wakes));
                let mut cx = Context::from_waker(&waker);
                // Install the counting waker on the semaphore before the session grant.
                assert!(
                    std::pin::pin!(tokio::task::unconstrained(waiter.as_mut()))
                        .poll(&mut cx)
                        .is_pending()
                );
            }
            let commit_permit = service.session_policy_commit.acquire().await.unwrap();
            session
                .notify_approval(
                    &approval.effective_approval_id(),
                    ReviewDecision::ApprovedForSession,
                )
                .await;
            // Consume the approval and stop while waiting for the commit permit.
            assert!(poll!(decision.as_mut()).is_pending());
            // The visible prompt closed, but the queued execution still holds tool results.
            assert!(*session.subscribe_elicitation_pause_state().borrow());
            service.record_call_outcome("execution-1", "original execution denial".to_string());
            assert!(poll!(decision.as_mut()).is_pending());
            assert_eq!(wakes.0.load(Ordering::Relaxed), 0);
            queued = Some((waiter, timing, started, wakes));
            drop(commit_permit);
            NetworkDecision::Allow
        }
    };
    assert_eq!(
        timeout(Duration::from_secs(5), &mut decision)
            .await
            .expect("finish cancelled or accepted review"),
        expected_decision,
    );
    if let Some((queued, timing, started, wakes)) = queued {
        assert!(
            wakes.0.load(Ordering::Relaxed) > 0,
            "the session grant must wake the queued request before it is polled again"
        );
        assert_eq!(
            timeout(Duration::from_secs(5), queued).await.unwrap(),
            NetworkDecision::Allow
        );
        assert!(!*session.subscribe_elicitation_pause_state().borrow());
        let work = timing.finish().unwrap();
        assert!(
            work.path
                .unwrap()
                .durations(started, work.ended_at)
                .user_wait
                > Duration::ZERO
        );
    }
    assert_eq!(
        service.session_approved_hosts.lock().await.contains(&key),
        expected_decision == NetworkDecision::Allow,
    );
    // A late callback must not resurrect the cancelled execution, even with a host grant.
    service.session_approved_hosts.lock().await.insert(key);
    assert_eq!(
        service
            .handle_inline_policy_request(Arc::clone(&session), request)
            .await,
        NetworkDecision::deny("not_allowed"),
    );
    assert_eq!(
        service.take_call_outcome("execution-1").await,
        Some("original execution denial".to_string())
    );
    {
        let pending = service.pending_host_approvals.lock().unwrap();
        assert!(pending.executions.is_empty());
        assert!(pending.manual_prompts.is_empty());
    }
    let mut resolved = Vec::new();
    while let Ok(event) = events.try_recv() {
        match event.msg {
            EventMsg::NetworkApprovalResolved { approval_id } => resolved.push(approval_id),
            EventMsg::ExecApprovalRequest(_) | EventMsg::GuardianAssessment(_) => {
                panic!("unexpected review after cancellation")
            }
            _ => {}
        }
    }
    assert_eq!(resolved, [approval.effective_approval_id()]);
    // The app-server may already have received Cancel when it learns this prompt was withdrawn.
    session
        .resolve_exec_approval(
            approval.effective_approval_id(),
            Some(approval.turn_id),
            ReviewDecision::Abort,
            /*submissions*/ None,
        )
        .await;
    assert!(session.active_turn.lock().await.is_some());
    session
        .abort_all_tasks(codex_protocol::protocol::TurnAbortReason::Interrupted)
        .await;
}

fn pending_key(host: HostApprovalKey, turn_id: &str, execution_id: &str) -> PendingHostApprovalKey {
    PendingHostApprovalKey {
        host,
        turn_id: turn_id.to_string(),
        execution_id: Some(execution_id.to_string()),
    }
}

#[test]
fn pending_approvals_are_deduped_within_one_execution() {
    let service = NetworkApprovalService::default();
    let key = pending_key(
        HostApprovalKey {
            environment_id: "local".to_string(),
            host: "example.com".to_string(),
            protocol: "http",
            port: 443,
        },
        "turn-1",
        "execution-1",
    );

    let (first, first_is_owner) = service.get_or_create_pending_approval(key.clone());
    let (second, second_is_owner) = service.get_or_create_pending_approval(key);

    assert!(first_is_owner);
    assert!(!second_is_owner);
    assert!(Arc::ptr_eq(&first, &second));
}

#[test]
fn pending_approvals_do_not_dedupe_across_ports() {
    let service = NetworkApprovalService::default();
    let first_host = HostApprovalKey {
        environment_id: "local".to_string(),
        host: "example.com".to_string(),
        protocol: "https",
        port: 443,
    };
    let second_host = HostApprovalKey {
        port: 8443,
        ..first_host.clone()
    };

    let (first, first_is_owner) =
        service.get_or_create_pending_approval(pending_key(first_host, "turn-1", "execution-1"));
    let (second, second_is_owner) =
        service.get_or_create_pending_approval(pending_key(second_host, "turn-1", "execution-1"));

    assert!(first_is_owner);
    assert!(second_is_owner);
    assert!(!Arc::ptr_eq(&first, &second));
}

#[test]
fn pending_approvals_do_not_dedupe_across_environments() {
    let service = NetworkApprovalService::default();
    let first_host = HostApprovalKey {
        environment_id: "local".to_string(),
        host: "example.com".to_string(),
        protocol: "https",
        port: 443,
    };
    let second_host = HostApprovalKey {
        environment_id: "remote".to_string(),
        ..first_host.clone()
    };

    let (first, first_is_owner) =
        service.get_or_create_pending_approval(pending_key(first_host, "turn-1", "execution-1"));
    let (second, second_is_owner) =
        service.get_or_create_pending_approval(pending_key(second_host, "turn-1", "execution-1"));

    assert!(first_is_owner);
    assert!(second_is_owner);
    assert!(!Arc::ptr_eq(&first, &second));
}

#[test]
fn pending_approvals_do_not_dedupe_across_execution_or_turn() {
    let service = NetworkApprovalService::default();
    let host = HostApprovalKey {
        environment_id: "remote".to_string(),
        host: "example.com".to_string(),
        protocol: "https",
        port: 443,
    };

    let (first, first_is_owner) =
        service.get_or_create_pending_approval(pending_key(host.clone(), "turn-1", "execution-1"));
    let (second, second_is_owner) =
        service.get_or_create_pending_approval(pending_key(host.clone(), "turn-1", "execution-2"));
    let (third, third_is_owner) =
        service.get_or_create_pending_approval(pending_key(host, "turn-2", "execution-1"));

    assert!(first_is_owner);
    assert!(second_is_owner);
    assert!(third_is_owner);
    assert!(!Arc::ptr_eq(&first, &second));
    assert!(!Arc::ptr_eq(&first, &third));
}

#[tokio::test]
async fn session_approved_hosts_are_scoped_by_environment() {
    let service = NetworkApprovalService::default();
    let local_key = HostApprovalKey {
        environment_id: "local".to_string(),
        host: "example.com".to_string(),
        protocol: "https",
        port: 443,
    };
    let remote_key = HostApprovalKey {
        environment_id: "remote".to_string(),
        ..local_key.clone()
    };
    assert!(service.can_discard_session_policy());
    service
        .session_approved_hosts
        .lock()
        .await
        .insert(local_key);
    assert!(!service.can_discard_session_policy());

    assert!(
        !service
            .session_approved_hosts
            .lock()
            .await
            .contains(&remote_key)
    );
    service.session_approved_hosts.lock().await.clear();
    service.session_denied_hosts.lock().await.insert(remote_key);
    assert!(!service.can_discard_session_policy());
}

#[tokio::test]
async fn session_approved_hosts_preserve_protocol_and_port_scope() {
    let source = NetworkApprovalService::default();
    {
        let mut approved_hosts = source.session_approved_hosts.lock().await;
        approved_hosts.extend([
            HostApprovalKey {
                environment_id: "local".to_string(),
                host: "example.com".to_string(),
                protocol: "https",
                port: 443,
            },
            HostApprovalKey {
                environment_id: "local".to_string(),
                host: "example.com".to_string(),
                protocol: "https",
                port: 8443,
            },
            HostApprovalKey {
                environment_id: "local".to_string(),
                host: "example.com".to_string(),
                protocol: "http",
                port: 80,
            },
        ]);
    }

    let seeded = NetworkApprovalService::default();
    source.sync_session_approved_hosts_to(&seeded).await;

    let mut copied = seeded
        .session_approved_hosts
        .lock()
        .await
        .iter()
        .cloned()
        .collect::<Vec<_>>();
    copied.sort_by(|a, b| {
        (&a.environment_id, &a.host, a.protocol, a.port).cmp(&(
            &b.environment_id,
            &b.host,
            b.protocol,
            b.port,
        ))
    });

    assert_eq!(
        copied,
        vec![
            HostApprovalKey {
                environment_id: "local".to_string(),
                host: "example.com".to_string(),
                protocol: "http",
                port: 80,
            },
            HostApprovalKey {
                environment_id: "local".to_string(),
                host: "example.com".to_string(),
                protocol: "https",
                port: 443,
            },
            HostApprovalKey {
                environment_id: "local".to_string(),
                host: "example.com".to_string(),
                protocol: "https",
                port: 8443,
            },
        ]
    );
}

#[tokio::test]
async fn session_policy_readers_wait_for_commit_and_replace_stale_grants() {
    let source = NetworkApprovalService::default();
    let key = HostApprovalKey {
        environment_id: "local".to_string(),
        host: "source.example.com".to_string(),
        protocol: "https",
        port: 443,
    };
    let target = NetworkApprovalService::default();
    {
        let mut approved_hosts = target.session_approved_hosts.lock().await;
        approved_hosts.insert(HostApprovalKey {
            environment_id: "local".to_string(),
            host: "stale.example.com".to_string(),
            protocol: "https",
            port: 8443,
        });
    }

    let permit = source.session_policy_commit.acquire().await.unwrap();
    assert!(!source.can_discard_session_policy());
    let decision = source.session_host_decision(&key);
    let snapshot = source.sync_session_approved_hosts_to(&target);
    tokio::pin!(decision, snapshot);
    assert!(poll!(decision.as_mut()).is_pending());
    assert!(poll!(snapshot.as_mut()).is_pending());

    source
        .session_approved_hosts
        .lock()
        .await
        .insert(key.clone());
    drop(permit);

    let (decision, ()) = tokio::join!(decision, snapshot);
    assert_eq!(decision, Some(NetworkDecision::Allow));
    assert_eq!(
        *target.session_approved_hosts.lock().await,
        HashSet::from([key.clone()])
    );
}

#[test_case(PendingApprovalDecision::AllowOnce, 1; "approve once wakes one waiter")]
#[test_case(PendingApprovalDecision::Deny, 1; "denial wakes one waiter")]
#[test_case(PendingApprovalDecision::AllowForSession, 3; "session grant wakes all waiters")]
#[tokio::test]
async fn manual_prompt_wakeups(decision: PendingApprovalDecision, expected: usize) {
    let (session, turn, _events) = crate::session::tests::make_session_and_context_with_rx().await;
    let service = &session.services.network_approval;
    let owner = |id: &str| {
        let host = HostApprovalKey {
            environment_id: "local".to_string(),
            host: "example.com".to_string(),
            protocol: "https",
            port: 443,
        };
        let key = pending_key(host, &turn.sub_id, id);
        let (pending, _) = service.get_or_create_pending_approval(key.clone());
        PendingHostApprovalOwner::new(service, key, pending, /*execution_cancellation*/ None)
    };
    let mut first = owner("first");
    first
        .review_user_prompt(
            &session,
            &turn,
            /*timing_call_id*/ None,
            "denied",
            std::future::ready(ApprovalResolution::user(ReviewDecision::Approved)),
        )
        .await;
    let mut owners = ["second", "third", "fourth"].map(owner);
    let mut waiters = owners.each_mut().map(|owner| {
        Box::pin(owner.review_user_prompt(
            &session,
            &turn,
            /*timing_call_id*/ None,
            "denied",
            std::future::pending(),
        ))
    });
    let wakes = Arc::new(WakeCount::default());
    let waker = Waker::from(Arc::clone(&wakes));
    let mut cx = Context::from_waker(&waker);
    for waiter in &mut waiters {
        assert!(waiter.as_mut().poll(&mut cx).is_pending());
    }

    first.complete(decision);
    assert_eq!(wakes.0.load(Ordering::Relaxed), expected);
}

#[tokio::test]
async fn dropping_pending_owner_denies_waiters_and_preserves_replacement() {
    let service = NetworkApprovalService::default();
    let (_registration_execution_cancellation, execution_cancellation) =
        register_call_with_default_shell_trigger(&service, "execution-1").await;
    let deferred = DeferredNetworkApproval {
        registration: Arc::new(_registration_execution_cancellation),
        cancellation_token: execution_cancellation.clone(),
        _execution_proxy: None,
    };
    let key = pending_key(
        HostApprovalKey {
            environment_id: "remote".to_string(),
            host: "example.com".to_string(),
            protocol: "https",
            port: 443,
        },
        "turn-1",
        "execution-1",
    );
    let (pending, is_owner) = service.get_or_create_pending_approval(key.clone());
    assert!(is_owner);
    let owner = PendingHostApprovalOwner::new(
        &service,
        key.clone(),
        Arc::clone(&pending),
        Some(execution_cancellation.clone()),
    );

    let first_waiter = pending.wait_for_decision();
    let second_waiter = pending.wait_for_decision();
    tokio::pin!(first_waiter, second_waiter);
    assert!(poll!(first_waiter.as_mut()).is_pending());
    assert!(poll!(second_waiter.as_mut()).is_pending());
    drop(owner);

    let decisions = timeout(Duration::from_secs(1), async {
        tokio::join!(first_waiter, second_waiter)
    })
    .await
    .expect("coalesced waiters should fail closed when their owner is dropped");
    assert_eq!(
        decisions,
        (PendingApprovalDecision::Deny, PendingApprovalDecision::Deny)
    );
    assert!(execution_cancellation.is_cancelled());
    let error = deferred
        .finish()
        .expect_err("abandoned approval should fail its execution closed");
    assert!(matches!(
        error,
        ToolError::Rejected(message) if message == ABANDONED_NETWORK_APPROVAL_MESSAGE
    ));

    let (replacement, is_owner) = service.get_or_create_pending_approval(key.clone());
    assert!(is_owner);
    assert!(!Arc::ptr_eq(&pending, &replacement));
    let replacement_owner = PendingHostApprovalOwner::new(
        &service,
        key.clone(),
        Arc::clone(&replacement),
        /*execution_cancellation*/ None,
    );

    let stale = Arc::new(PendingHostApproval::new());
    drop(PendingHostApprovalOwner::new(
        &service,
        key.clone(),
        Arc::clone(&stale),
        /*execution_cancellation*/ None,
    ));
    assert_eq!(
        stale.wait_for_decision().await,
        PendingApprovalDecision::Deny
    );

    let (current, is_owner) = service.get_or_create_pending_approval(key);
    assert!(!is_owner);
    assert!(Arc::ptr_eq(&current, &replacement));
    replacement_owner.complete(PendingApprovalDecision::AllowOnce);
    assert_eq!(
        replacement.wait_for_decision().await,
        PendingApprovalDecision::AllowOnce
    );
}

#[tokio::test]
async fn pending_owner_cancels_execution_only_for_denial() {
    let service = NetworkApprovalService::default();
    let key = pending_key(
        HostApprovalKey {
            environment_id: "remote".to_string(),
            host: "example.com".to_string(),
            protocol: "https",
            port: 443,
        },
        "turn-1",
        "execution-1",
    );
    let (pending, is_owner) = service.get_or_create_pending_approval(key.clone());
    assert!(is_owner);
    let execution_cancellation = CancellationToken::new();
    let mut owner = PendingHostApprovalOwner::new(
        &service,
        key.clone(),
        Arc::clone(&pending),
        Some(execution_cancellation.clone()),
    );
    owner.set_decision_on_drop(PendingApprovalDecision::AllowForSession);

    drop(owner);

    assert!(!execution_cancellation.is_cancelled());
    assert_eq!(
        pending.wait_for_decision().await,
        PendingApprovalDecision::AllowForSession
    );

    let (pending, is_owner) = service.get_or_create_pending_approval(key.clone());
    assert!(is_owner);
    let execution_cancellation = CancellationToken::new();
    PendingHostApprovalOwner::new(
        &service,
        key,
        Arc::clone(&pending),
        Some(execution_cancellation.clone()),
    )
    .complete(PendingApprovalDecision::Deny);

    assert!(execution_cancellation.is_cancelled());
    assert_eq!(
        pending.wait_for_decision().await,
        PendingApprovalDecision::Deny
    );
}

#[test]
fn allow_once_and_allow_for_session_both_allow_network() {
    assert_eq!(
        PendingApprovalDecision::AllowOnce.to_network_decision(),
        NetworkDecision::Allow
    );
    assert_eq!(
        PendingApprovalDecision::AllowForSession.to_network_decision(),
        NetworkDecision::Allow
    );
}

#[test]
fn only_never_policy_disables_network_approval_flow() {
    assert!(!allows_network_approval_flow(AskForApproval::Never));
    assert!(allows_network_approval_flow(AskForApproval::OnRequest));
    assert!(allows_network_approval_flow(AskForApproval::UnlessTrusted));
}

#[test]
fn network_approval_flow_is_limited_to_restricted_sandbox_modes() {
    assert!(permission_profile_allows_network_approval_flow(
        &PermissionProfile::read_only()
    ));
    assert!(permission_profile_allows_network_approval_flow(
        &PermissionProfile::workspace_write()
    ));
    assert!(!permission_profile_allows_network_approval_flow(
        &PermissionProfile::Disabled
    ));
    assert!(!permission_profile_allows_network_approval_flow(
        &PermissionProfile::External {
            network: NetworkSandboxPolicy::Restricted,
        }
    ));
}

fn denied_blocked_request(host: &str) -> BlockedRequest {
    BlockedRequest::new(BlockedRequestArgs {
        host: host.to_string(),
        reason: "not_allowed".to_string(),
        client: None,
        method: None,
        mode: None,
        protocol: "http".to_string(),
        decision: Some("deny".to_string()),
        source: Some("decider".to_string()),
        port: Some(80),
    })
}

fn denied_blocked_request_for_execution(host: &str, execution_id: &str) -> BlockedRequest {
    let mut blocked = denied_blocked_request(host);
    blocked.execution_id = Some(execution_id.to_string());
    blocked
}

async fn register_call_with_default_shell_trigger(
    service: &NetworkApprovalService,
    registration_id: &str,
) -> (NetworkApprovalRegistration, CancellationToken) {
    let cancellation_token = CancellationToken::new();
    let registration = service.register_call(ActiveNetworkApprovalCall {
        registration_id: registration_id.to_string(),
        turn_id: "turn-1".to_string(),
        root_turn_id: None,
        tool_name: ToolName::plain("exec_command"),
        trigger: GuardianNetworkAccessTrigger {
            call_id: registration_id.to_string(),
            tool_name: "exec_command".to_string(),
            command: vec!["curl".to_string(), "https://example.com".to_string()],
            cwd: PathUri::from_abs_path(&test_path_buf("/tmp").abs()),
            sandbox_permissions: SandboxPermissions::UseDefault,
            additional_permissions: None,
            justification: None,
            tty: None,
        },
        command: "curl https://example.com".to_string(),
        environment_id: "local".to_string(),
        permission_profile: PermissionProfile::workspace_write(),
        environments: TurnEnvironmentSnapshot::default(),
        cancellation_token: cancellation_token.clone(),
    });
    (registration, cancellation_token)
}

#[tokio::test]
async fn active_call_preserves_triggering_command_context() {
    let service = NetworkApprovalService::default();
    let tool_name = ToolName::namespaced("mcp__example", "exec_command");
    let expected = GuardianNetworkAccessTrigger {
        call_id: "call-1".to_string(),
        tool_name: tool_name.to_string(),
        command: vec!["curl".to_string(), "https://example.com".to_string()],
        cwd: PathUri::parse("file:///C:/repo").expect("valid Windows path URI"),
        sandbox_permissions: SandboxPermissions::UseDefault,
        additional_permissions: None,
        justification: Some("fetch release metadata".to_string()),
        tty: None,
    };

    let _registration = service.register_call(ActiveNetworkApprovalCall {
        registration_id: "registration-1".to_string(),
        turn_id: "turn-1".to_string(),
        root_turn_id: Some("issuing-root".to_string()),
        trigger: expected.clone(),
        tool_name: tool_name.clone(),
        command: "curl https://example.com".to_string(),
        environment_id: "remote".to_string(),
        permission_profile: PermissionProfile::workspace_write(),
        environments: TurnEnvironmentSnapshot::default(),
        cancellation_token: CancellationToken::new(),
    });

    let request = NetworkPolicyRequest {
        protocol: NetworkProtocol::Http,
        host: "example.com".to_string(),
        port: 80,
        execution_id: Some("registration-1".to_string()),
        environment_id: Some("remote".to_string()),
        client_addr: None,
        method: None,
        command: None,
        exec_policy_hint: None,
        disconnect: None,
        cancellation: None,
    };
    let attributed = service
        .resolve_request_attribution(&request)
        .await
        .expect("tagged request should resolve");
    assert_eq!(
        attributed.reviewed_action_root_turn_id.as_deref(),
        Some("issuing-root")
    );
    let call = attributed.owner_call.expect("registered execution");

    assert_eq!(&call.trigger, &expected);
    assert_eq!(call.tool_name, tool_name);
    assert_eq!(call.command, "curl https://example.com");
    assert_eq!(call.environment_id, "remote");

    let untagged = service
        .resolve_request_attribution(&NetworkPolicyRequest {
            execution_id: None,
            ..request
        })
        .await
        .expect("untagged request can use current settings");
    assert_eq!(
        (
            untagged.owner_call.is_some(),
            untagged.reviewed_action_root_turn_id
        ),
        (true, None)
    );
}

#[tokio::test]
async fn multiple_active_calls_are_ambiguous_even_in_the_same_environment() {
    let service = NetworkApprovalService::default();
    let (_registration_1, _) =
        register_call_with_default_shell_trigger(&service, "registration-1").await;
    let (_registration_2, _) =
        register_call_with_default_shell_trigger(&service, "registration-2").await;

    match service.resolve_active_call_attribution().await {
        ActiveNetworkApprovalAttribution::Ambiguous => {}
        ActiveNetworkApprovalAttribution::None | ActiveNetworkApprovalAttribution::Single(_) => {
            panic!("multiple active calls should be ambiguous")
        }
    }
}

#[tracing_test::traced_test]
#[tokio::test]
async fn blocked_request_observer_logs_denial_and_sets_policy_outcome_for_owner_call() {
    let service = Arc::new(NetworkApprovalService::default());
    let (_registration_cancellation_token, cancellation_token) =
        register_call_with_default_shell_trigger(&service, "registration-1").await;

    let observer = build_blocked_request_observer(Arc::clone(&service));
    let mut blocked = denied_blocked_request("example.com");
    blocked.client = Some("curl".to_string());
    blocked.method = Some("GET".to_string());
    blocked.mode = Some(codex_network_proxy::NetworkMode::Limited);
    observer.on_blocked_request(blocked).await;

    assert!(logs_contain(concat!(
        "recorded sandbox violation: resource=network backend=managed_network_proxy ",
        "protocol=http host=example.com port=Some(80) reason=not_allowed ",
        r#"method=Some("GET") mode=Some(Limited) client=Some("curl") decision=Some("deny") source=Some("decider")"#,
    )));
    assert!(cancellation_token.is_cancelled());
    assert_eq!(
            service.take_call_outcome("registration-1").await,
            Some(
                "Network access to \"example.com\" was blocked: domain is not on the allowlist for the current sandbox mode.".to_string()
            )
        );
}

#[tokio::test]
async fn blocked_request_does_not_override_recorded_approval_outcome() {
    let service = NetworkApprovalService::default();
    let (_registration_1, _) =
        register_call_with_default_shell_trigger(&service, "registration-1").await;
    let rejection = "approval client unavailable";

    service.record_call_outcome("registration-1", rejection.to_string());
    service
        .record_blocked_request(denied_blocked_request("example.com"))
        .await;

    let error =
        network_approval_outcome_to_result(service.take_call_outcome("registration-1").await)
            .expect_err("approval denial should remain an error");
    assert!(matches!(error, ToolError::Rejected(message) if message == rejection));
}

#[tokio::test]
async fn specific_approval_outcome_replaces_earlier_blocked_request() {
    let service = NetworkApprovalService::default();
    let (_registration_1, _) =
        register_call_with_default_shell_trigger(&service, "registration-1").await;
    let rejection = "specific approval rejection";

    service
        .record_blocked_request(denied_blocked_request("example.com"))
        .await;
    service.record_call_outcome("registration-1", rejection.to_string());

    let error =
        network_approval_outcome_to_result(service.take_call_outcome("registration-1").await)
            .expect_err("specific approval denial should replace blocked policy denial");
    assert!(matches!(error, ToolError::Rejected(message) if message == rejection));
}

#[tokio::test]
async fn disconnect_fallback_preserves_earlier_approval_outcome() {
    let service = NetworkApprovalService::default();
    let (_registration_cancellation, cancellation) =
        register_call_with_default_shell_trigger(&service, "registration-1").await;
    let denial = "approval client unavailable";

    service.record_call_outcome("registration-1", denial.to_string());
    service.record_call_outcome_if_absent("registration-1", "network disconnected".to_string());

    assert!(cancellation.is_cancelled());
    assert_eq!(
        service.take_call_outcome("registration-1").await,
        Some(denial.to_string())
    );
}

#[tokio::test]
async fn disconnect_fallback_cancels_execution_and_yields_to_explicit_denial() {
    let service = NetworkApprovalService::default();
    let (_registration_cancellation, cancellation) =
        register_call_with_default_shell_trigger(&service, "registration-1").await;
    let disconnect = "network disconnected";
    let denial = "explicit approval denial";

    service.record_call_outcome_if_absent("registration-1", disconnect.to_string());
    assert!(cancellation.is_cancelled());
    assert_eq!(
        service.take_call_outcome("registration-1").await,
        Some(disconnect.to_string())
    );

    service.record_call_outcome_if_absent("registration-1", disconnect.to_string());
    service.record_call_outcome("registration-1", denial.to_string());
    assert_eq!(
        service.take_call_outcome("registration-1").await,
        Some(denial.to_string())
    );
}

#[tokio::test]
async fn latest_specific_approval_outcome_replaces_earlier_specific_outcome() {
    let service = NetworkApprovalService::default();
    let (_registration_1, _) =
        register_call_with_default_shell_trigger(&service, "registration-1").await;

    service.record_call_outcome("registration-1", "earlier approval rejection".to_string());
    service.record_call_outcome("registration-1", "latest approval rejection".to_string());

    let error =
        network_approval_outcome_to_result(service.take_call_outcome("registration-1").await)
            .expect_err("latest approval rejection should remain an error");
    assert!(matches!(
        error,
        ToolError::Rejected(message) if message == "latest approval rejection"
    ));
}

#[test]
fn approval_denial_messages_are_bounded_for_model_context() {
    let rejection = "x".repeat(40_000);

    let error = network_approval_outcome_to_result(Some(rejection))
        .expect_err("approval denial should remain an error");
    let ToolError::Rejected(message) = error else {
        panic!("approval denial should produce a rejected tool error");
    };

    assert!(codex_utils_string::approx_token_count(&message) < 1_000);
    assert!(message.contains("tokens truncated"));
}

#[tokio::test]
async fn deferred_finish_reuses_denial_result_after_first_consumer() {
    let service = NetworkApprovalService::default();
    let (_registration_cancellation_token, cancellation_token) =
        register_call_with_default_shell_trigger(&service, "registration-1").await;
    let deferred = DeferredNetworkApproval {
        registration: Arc::new(_registration_cancellation_token),
        cancellation_token,
        _execution_proxy: None,
    };
    service.record_call_outcome("registration-1", "network denied".to_string());

    let first = deferred
        .finish()
        .expect_err("first consumer should see denial");
    let observer = deferred.clone();
    drop(deferred);
    let second = observer
        .finish()
        .expect_err("second consumer should reuse denial");

    assert!(matches!(first, ToolError::Rejected(message) if message == "network denied"));
    assert!(matches!(second, ToolError::Rejected(message) if message == "network denied"));
}

#[tokio::test]
async fn record_call_outcome_ignores_inactive_call() {
    let service = NetworkApprovalService::default();
    let (_registration_cancellation_token, cancellation_token) =
        register_call_with_default_shell_trigger(&service, "registration-1").await;
    drop(_registration_cancellation_token);

    service.record_call_outcome("registration-1", "network denied".to_string());

    assert!(!cancellation_token.is_cancelled());
    assert_eq!(service.take_call_outcome("registration-1").await, None);
}

#[tokio::test]
async fn record_blocked_request_ignores_ambiguous_unattributed_blocked_requests() {
    let service = NetworkApprovalService::default();
    let (_registration_1, _) =
        register_call_with_default_shell_trigger(&service, "registration-1").await;
    let (_registration_2, _) =
        register_call_with_default_shell_trigger(&service, "registration-2").await;

    service
        .record_blocked_request(denied_blocked_request("example.com"))
        .await;

    assert_eq!(service.take_call_outcome("registration-1").await, None);
    assert_eq!(service.take_call_outcome("registration-2").await, None);
}

#[tokio::test]
async fn attributed_blocked_request_targets_one_of_multiple_active_calls() {
    let service = NetworkApprovalService::default();
    let (_registration_first, first) =
        register_call_with_default_shell_trigger(&service, "registration-1").await;
    let (_registration_second, second) =
        register_call_with_default_shell_trigger(&service, "registration-2").await;

    service
        .record_blocked_request(denied_blocked_request_for_execution(
            "example.com",
            "registration-2",
        ))
        .await;

    assert!(!first.is_cancelled());
    assert!(second.is_cancelled());
    assert_eq!(service.take_call_outcome("registration-1").await, None);
    assert_eq!(
        service.take_call_outcome("registration-2").await,
        Some(
            "Network access to \"example.com\" was blocked: domain is not on the allowlist for the current sandbox mode.".to_string()
        )
    );
}

#[tokio::test]
async fn deferred_registration_keeps_attribution_until_last_owner_drops() {
    let service = NetworkApprovalService::default();
    let (registration, cancellation_token) =
        register_call_with_default_shell_trigger(&service, "registration-1").await;
    let deferred = DeferredNetworkApproval {
        registration: Arc::new(registration),
        cancellation_token: cancellation_token.clone(),
        _execution_proxy: None,
    };
    let observer = deferred.clone();
    drop(deferred);

    service
        .record_blocked_request(denied_blocked_request("example.com"))
        .await;
    assert!(
        cancellation_token.is_cancelled(),
        "the remaining owner still receives denials"
    );
    drop(observer);
    assert!(service.resolve_single_active_call().await.is_none());
    assert_eq!(service.take_call_outcome("registration-1").await, None);
}
