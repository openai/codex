use super::*;
use crate::config::Constrained;
use crate::session::NetworkApprovalTurn;
use crate::session::step_settings::StepSettingsUpdate;
use crate::session::tests::NeverEndingTask;
use crate::session::tests::make_session_and_context;
use crate::session::tests::make_session_and_context_with_rx;
use crate::session::tests::submit_steer_only;
use crate::state::TaskKind;
use codex_features::Feature;
use codex_protocol::AgentPath;
use codex_protocol::approvals::ExecApprovalKind;
use codex_protocol::config_types::ApprovalsReviewer;
use codex_protocol::config_types::CollaborationMode;
use codex_protocol::config_types::ModeKind;
use codex_protocol::config_types::ServiceTier;
use codex_protocol::config_types::Settings;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::CodexErrorInfo;
use codex_protocol::protocol::ErrorEvent;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::InterAgentCommunication;
use codex_protocol::protocol::NetworkApprovalContext;
use codex_protocol::protocol::ReviewDecision;
use codex_protocol::protocol::ThreadSettingsOverrides;
use codex_protocol::protocol::TurnAbortReason;
use codex_user_input::ResolvedUserInput;
use codex_utils_absolute_path::AbsolutePathBuf;
use core_test_support::test_codex::local_selections;
use futures::FutureExt;
use pretty_assertions::assert_eq;
use std::time::Duration;
use test_case::test_case;
use uuid::Uuid;

fn user_message(text: &str) -> ResponseItem {
    ResponseItem::Message {
        status: None,
        encrypted_content: None,
        id: None,
        role: "user".to_string(),
        content: vec![ContentItem::InputText {
            text: text.to_string(),
        }],
        phase: None,
        internal_chat_message_metadata_passthrough: None,
    }
}

async fn submit_start_only(
    session: &Arc<Session>,
    input: SubmittedTurnInput,
) -> TurnInputSubmission {
    handle(
        session,
        TurnInputRequest::new(input),
        TurnInputMode::StartIfIdle,
        "test-submission".to_string(),
    )
    .await
    .expect("start-only submission should be valid")
}

async fn replace_task(session: &Arc<Session>, first: &Arc<TurnContext>) -> Arc<TurnContext> {
    let task = NeverEndingTask::regular();
    session
        .spawn_task(Arc::clone(first), Vec::new(), task)
        .await;
    session.abort_all_tasks(TurnAbortReason::Interrupted).await;
    let current = session
        .new_turn_with_default_settings(first.sub_id.clone(), Default::default())
        .await;
    session
        .spawn_task(Arc::clone(&current), Vec::new(), task)
        .await;
    current
}

#[tokio::test]
async fn new_context_request_belongs_to_one_turn_and_window() {
    let (session, first) = make_session_and_context().await;
    session.request_new_context_window(&first).await;

    // Recovery can reuse the public ID without inheriting the old worker's reset.
    let next = session
        .new_turn_with_default_settings(first.sub_id.clone(), Default::default())
        .await;
    assert!(!session.take_new_context_window_request(&next).await);
    assert!(session.take_new_context_window_request(&first).await);
    assert!(!session.take_new_context_window_request(&first).await);

    session.request_new_context_window(&next).await;
    session.advance_auto_compact_window().await;
    assert!(!session.take_new_context_window_request(&next).await);
}

#[tokio::test]
async fn aborting_a_reservation_keeps_its_input_out_of_the_replacement() {
    let (session, first, _events) = make_session_and_context_with_rx().await;
    let reservation = {
        let mut active = session.active_turn.lock().await;
        let turn = active.insert(ActiveTurn::default());
        Arc::clone(&turn.turn_state)
    };
    session
        .inject_if_running(vec![user_message("only for the reservation")])
        .await
        .unwrap();
    session.abort_all_tasks(TurnAbortReason::Replaced).await;
    assert!(session.active_turn.lock().await.is_none());

    let next = session
        .new_turn_with_default_settings(first.sub_id.clone(), Default::default())
        .await;
    session
        .spawn_task(Arc::clone(&next), Vec::new(), NeverEndingTask::regular())
        .await;
    // The old start finished preparing its input after the replacement took the slot.
    let late = TurnInput::ResponseItem(user_message("late").into());
    assert_eq!(
        session
            .start_reserved_task(first, &reservation, Vec::new(), Some(Box::new(late.into())))
            .await,
        TurnInputSubmission::NotSubmitted {
            reason: NotSubmittedReason::Superseded
        },
    );
    assert!(session.take_for_sampling(&next).await.unwrap().is_empty());
    session.abort_all_tasks(TurnAbortReason::Interrupted).await;
}

#[tokio::test]
async fn a_steer_only_preempts_a_listening_request() {
    let (session, turn, _events) = make_session_and_context_with_rx().await;
    session
        .spawn_task(Arc::clone(&turn), Vec::new(), NeverEndingTask::regular())
        .await;
    let finished = tokio_util::sync::CancellationToken::new();
    drop(session.watch_user_input(&turn, finished.clone()).await);
    let steer = || {
        submit_steer_only(
            &session,
            vec![ResolvedUserInput::text("correction".to_string())],
            &turn.sub_id,
        )
    };
    steer().await;
    assert!(!finished.is_cancelled());
    let late = tokio_util::sync::CancellationToken::new();
    let _late = session.watch_user_input(&turn, late.clone()).await;
    assert!(late.is_cancelled());
    session.take_for_sampling(&turn).await.unwrap();

    let current = tokio_util::sync::CancellationToken::new();
    let _current = session.watch_user_input(&turn, current.clone()).await;
    session
        .inject_if_running(vec![user_message("injected context")])
        .await
        .unwrap();
    assert!(!current.is_cancelled());
    steer().await;
    assert!(current.is_cancelled());
    session.abort_all_tasks(TurnAbortReason::Interrupted).await;
}

#[tokio::test]
async fn stale_execution_cannot_close_a_reused_turn_id() {
    let (session, first, events) = make_session_and_context_with_rx().await;
    let current = replace_task(&session, &first).await;
    session
        .interrupt_turn_with_warning(
            Arc::clone(&first),
            EventMsg::GuardianWarning(codex_protocol::protocol::WarningEvent {
                message: "delayed denial".into(),
            }),
            /*error*/ None,
        )
        .await;
    while let Ok(event) = events.try_recv() {
        assert!(!matches!(event.msg, EventMsg::GuardianWarning(_)));
    }

    assert!(
        !session
            .abort_turn_if_active(&first, TurnAbortReason::Interrupted, /*error*/ None)
            .await
    );
    let _ = session
        .try_finish_turn(Arc::clone(&first), Ok(None), /*can_continue*/ false)
        .await;

    assert!(
        session
            .turn_context_for_sub_id(&current.sub_id)
            .await
            .is_some()
    );
    session.abort_all_tasks(TurnAbortReason::Interrupted).await;
}

#[tokio::test]
async fn stale_execution_cannot_consume_replacement_input() {
    let (session, first, _events) = make_session_and_context_with_rx().await;
    let current = replace_task(&session, &first).await;
    let note = InterAgentCommunication::new(
        AgentPath::try_from("/root/worker").unwrap(),
        AgentPath::root(),
        Vec::new(),
        "Use staging instead.".into(),
        /*trigger_turn*/ false,
    )
    .to_model_input_item();
    session
        .inject_client_response_items(vec![note.clone()], &current)
        .await
        .unwrap();
    let error = session.has_input_for_sampling(&first).await.unwrap_err();
    assert!(matches!(error.details(), CodexErrorDetails::TurnAborted));
    let error = session.take_for_sampling(&first).await.unwrap_err();
    assert!(matches!(error.details(), CodexErrorDetails::TurnAborted));
    session.defer_mailbox_delivery_to_next_turn(&first).await;
    // A different model view of the replacement still owns this input.
    let view = current
        .with_model("gpt-5.4".into(), &session.services.models_manager)
        .await;
    assert!(session.has_input_for_sampling(&view).await.unwrap());
    assert_eq!(
        session.take_for_sampling(&current).await.unwrap(),
        vec![InputQueueEntry::from(TurnInput::ResponseItem(note.into()))]
    );
    session.abort_all_tasks(TurnAbortReason::Interrupted).await;
}

#[tokio::test]
async fn stale_execution_approvals_follow_the_requester_or_the_serving_task() {
    let (session, first, events) = make_session_and_context_with_rx().await;
    let current = replace_task(&session, &first).await;
    let cwd = first
        .initial_environments
        .turn_environments()
        .next()
        .expect("turn environment")
        .cwd();
    let request = |kind, network| {
        session.request_command_approval(
            &first,
            kind,
            crate::guardian::GuardianReviewContext::from(Arc::clone(&first)).model_context(),
            "late-command".into(),
            /*timing_call_id*/ None,
            /*approval_id*/ None,
            /*environment_id*/ None,
            vec!["echo".into()],
            cwd.clone(),
            /*reason*/ None,
            network,
            /*proposed_execpolicy_amendment*/ None,
            /*additional_permissions*/ None,
            /*available_decisions*/ None,
            /*command_environment*/ None,
            /*command_approval*/ None,
        )
    };
    let origin = (
        NetworkApprovalContext {
            host: "example.com".into(),
            protocol: codex_protocol::approvals::NetworkApprovalProtocol::Https,
        },
        NetworkApprovalTurn::Originating,
    );
    // No replacement prompt should open for the old execution's network policy.
    assert_eq!(
        tokio::time::timeout(
            Duration::from_secs(5),
            request(ExecApprovalKind::Command, Some(origin))
        )
        .await
        .expect("stale request opened a prompt"),
        ReviewDecision::Abort
    );

    let cancel_prompt = async || {
        while !matches!(
            events.recv().await.expect("prompt").msg,
            EventMsg::ExecApprovalRequest(_)
        ) {}
        session
            .resolve_exec_approval(
                "late-command".into(),
                Some(first.sub_id.clone()),
                ReviewDecision::Abort,
                /*submissions*/ None,
            )
            .await;
    };
    // Managed decisions belong to the requester. Ordinary command approvals
    // can ask the current task to service a yielded cell.
    for (kind, stays_active) in [
        (ExecApprovalKind::HumanCommand, true),
        (ExecApprovalKind::Command, false),
    ] {
        let (decision, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(request(kind, /*network*/ None), cancel_prompt())
        })
        .await
        .unwrap_or_else(|_| panic!("no {kind:?} decision"));
        assert_eq!(decision, ReviewDecision::Abort);
        assert_eq!(
            session
                .turn_context_for_sub_id(&current.sub_id)
                .await
                .is_some(),
            stays_active
        );
    }
}

#[tokio::test]
async fn steering_does_not_wait_for_realtime_history() {
    let (mut session, turn_context) = make_session_and_context().await;
    session.realtime_history = Some(tokio::sync::Mutex::new(Default::default()));
    let session = Arc::new(session);
    let turn_context = Arc::new(turn_context);
    session
        .spawn_task(
            Arc::clone(&turn_context),
            Vec::new(),
            NeverEndingTask::regular(),
        )
        .await;

    let history = session.realtime_history.as_ref().expect("realtime history");
    // Pause a handoff while it waits for the realtime recorder. The queued
    // handoff has the next lock, but ordinary text must still be accepted.
    let handoff = session.lock_active_with(history);
    tokio::pin!(handoff);
    {
        let _recorder = history.lock().await;
        assert!(handoff.as_mut().now_or_never().is_none());
    }
    assert!(history.try_lock().is_err());
    for mode in [
        TurnInputMode::StartOrSteer,
        TurnInputMode::Steer {
            expected_turn_id: turn_context.sub_id.clone(),
        },
    ] {
        let submission = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            handle(
                &session,
                TurnInputRequest::user_input(vec![ResolvedUserInput::text(
                    "steer without waiting for persistence".to_string(),
                )]),
                mode,
                "steer-submission".to_string(),
            ),
        )
        .await
        .expect("steering must not wait for the realtime recorder")
        .expect("steering should succeed");
        assert_eq!(
            submission,
            TurnInputSubmission::Steered {
                root_turn_id: turn_context.sub_id.clone(),
                turn_id: turn_context.sub_id.clone()
            }
        );
    }
    drop(handoff.await);
    session.abort_all_tasks(TurnAbortReason::Interrupted).await;
}

#[tokio::test]
async fn accepted_input_applies_thread_settings() {
    let (session, turn_context, _rx) = make_session_and_context_with_rx().await;
    let config = session.get_config().await;
    handle(
        &session,
        TurnInputRequest::user_input(vec![ResolvedUserInput::text("hello".to_string())])
            .with_thread_settings(ThreadSettingsOverrides {
                environments: Some(local_selections(config.cwd.clone()).into_requests()),
                approval_policy: Some(config.permissions.approval_policy.value()),
                approvals_reviewer: Some(codex_config::types::ApprovalsReviewer::AutoReview),
                permission_profile: Some(config.permissions.effective_permission_profile()),
                summary: config.model_reasoning_summary,
                personality: config.personality,
                collaboration_mode: Some(CollaborationMode {
                    mode: ModeKind::Default,
                    settings: Settings {
                        model: turn_context.model_info().slug.clone(),
                        reasoning_effort: config.model_reasoning_effort.clone(),
                        developer_instructions: None,
                    },
                }),
                ..Default::default()
            }),
        TurnInputMode::StartOrSteer,
        "sub-1".to_string(),
    )
    .await
    .expect("submit user turn");

    let state = session.state.lock().await;
    assert_eq!(
        state.session_configuration.step_settings.approvals_reviewer,
        codex_config::types::ApprovalsReviewer::AutoReview
    );
    assert!(
        session.mcp_refresh.is_pending(),
        "server elicitation authority changes must refresh MCP state"
    );
}

#[tokio::test]
async fn start_only_rejects_active_turn_without_injecting() {
    let (session, turn_context, _rx) = make_session_and_context_with_rx().await;
    session
        .spawn_task(
            Arc::clone(&turn_context),
            Vec::new(),
            NeverEndingTask::regular(),
        )
        .await;

    let input = SubmittedTurnInput::ResponseItem(user_message("synthetic idle input"));
    let submission = submit_start_only(&session, input).await;

    assert_eq!(
        TurnInputSubmission::NotSubmitted {
            reason: NotSubmittedReason::NotIdle,
        },
        submission
    );
    assert_eq!(
        Vec::<InputQueueEntry>::new(),
        session
            .input_queue
            .get_pending_input(&session.active_turn)
            .await
    );

    session.abort_all_tasks(TurnAbortReason::Interrupted).await;
}

#[tokio::test]
async fn saved_message_wake_checks_the_last_started_turn_during_admission() {
    let (session, _, _rx) = make_session_and_context_with_rx().await;
    *session.active_turn.lock().await = Some(ActiveTurn::default());
    for (last_started, reason) in [
        ("original", NotSubmittedReason::NotIdle),
        ("successor", NotSubmittedReason::Superseded),
    ] {
        session.state.lock().await.last_started_turn_id = Some(last_started.into());
        let result = handle(
            &session,
            TurnInputRequest::user_input(vec![]),
            TurnInputMode::ContinueIfIdle {
                expected_previous_turn_id: "original".into(),
            },
            "wake".into(),
        )
        .await
        .unwrap();
        assert_eq!(result, TurnInputSubmission::NotSubmitted { reason });
    }
}

#[tokio::test]
async fn recovery_rejects_active_turn_without_injecting_or_applying_settings() {
    let (session, turn_context, _rx) = make_session_and_context_with_rx().await;
    let original_approval_policy = session
        .get_config()
        .await
        .permissions
        .approval_policy
        .value();
    session
        .spawn_task(
            Arc::clone(&turn_context),
            Vec::new(),
            NeverEndingTask::regular(),
        )
        .await;

    let submission = handle_recovery(
        &session,
        ThreadSettingsOverrides {
            approval_policy: Some(AskForApproval::Never),
            ..Default::default()
        },
        TurnStartOptions::default(),
        "recovered-turn".to_string(),
    )
    .await
    .expect("recovery should return a typed rejection");

    assert_eq!(
        submission,
        TurnInputSubmission::NotSubmitted {
            reason: NotSubmittedReason::NotIdle,
        }
    );
    assert_eq!(
        session
            .get_config()
            .await
            .permissions
            .approval_policy
            .value(),
        original_approval_policy
    );
    assert_eq!(
        session
            .input_queue
            .get_pending_input(&session.active_turn)
            .await,
        Vec::<InputQueueEntry>::new()
    );

    session.abort_all_tasks(TurnAbortReason::Interrupted).await;
}

#[tokio::test]
async fn start_only_rejects_current_plan_before_validating_settings() {
    let (session, _turn_context, _rx) = make_session_and_context_with_rx().await;
    let default_mode = session.collaboration_mode().await;
    {
        let mut state = session.state.lock().await;
        let settings = Arc::make_mut(&mut state.session_configuration.step_settings);
        settings.collaboration_mode.mode = ModeKind::Plan;
        settings.approval_policy = Constrained::allow_only(AskForApproval::OnRequest);
    }
    let desired_settings = session.thread_settings_snapshot().await;
    let invalid_override = ThreadSettingsOverrides {
        collaboration_mode: Some(default_mode.clone()),
        approval_policy: Some(AskForApproval::Never),
        ..Default::default()
    };

    // Current Plan takes precedence even when the request would leave Plan or
    // fail settings validation. Nothing has been reserved or applied yet.
    let submission = handle(
        &session,
        TurnInputRequest::new(SubmittedTurnInput::ResponseItem(user_message(
            "synthetic idle input",
        )))
        .with_thread_settings(invalid_override.clone()),
        TurnInputMode::StartIfIdle,
        "automatic-plan-submission".to_string(),
    )
    .await
    .expect("current Plan must reject before settings validation");
    assert_eq!(
        submission,
        TurnInputSubmission::NotSubmitted {
            reason: NotSubmittedReason::PlanMode,
        }
    );
    assert_eq!(session.thread_settings_snapshot().await, desired_settings);
    assert!(session.active_turn.lock().await.is_none());

    session
        .update_settings(SessionSettingsUpdate {
            step_settings: StepSettingsUpdate {
                collaboration_mode: Some(default_mode),
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .expect("explicit settings may leave Plan mode");
    let desired_settings = session.thread_settings_snapshot().await;
    let result = handle(
        &session,
        TurnInputRequest::new(SubmittedTurnInput::ResponseItem(user_message(
            "invalid automatic input",
        )))
        .with_thread_settings(invalid_override),
        TurnInputMode::StartIfIdle,
        "invalid-automatic-submission".to_string(),
    )
    .await;
    let error = result.expect_err("invalid automatic settings must be rejected");
    assert!(matches!(
        error.details(),
        CodexErrorDetails::InvalidRequest(_)
    ));
    assert_eq!(session.thread_settings_snapshot().await, desired_settings);
    assert!(session.active_turn.lock().await.is_none());
    assert_eq!(
        Vec::<InputQueueEntry>::new(),
        session
            .input_queue
            .get_pending_input(&session.active_turn)
            .await
    );
}

#[tokio::test]
async fn prepared_user_updates_merge_with_settings_at_turn_start() {
    for (requested, intervening) in [
        (
            ThreadSettingsOverrides {
                effort: Some(Some(ReasoningEffort::High)),
                ..Default::default()
            },
            ThreadSettingsOverrides {
                model: Some("gpt-5.2".to_string()),
                ..Default::default()
            },
        ),
        (
            ThreadSettingsOverrides {
                model: Some("gpt-5.2".to_string()),
                ..Default::default()
            },
            ThreadSettingsOverrides {
                effort: Some(Some(ReasoningEffort::High)),
                ..Default::default()
            },
        ),
    ] {
        let (session, _turn_context, _rx) = make_session_and_context_with_rx().await;
        let initial = CollaborationMode {
            mode: ModeKind::Default,
            settings: Settings {
                model: "gpt-5.4".to_string(),
                reasoning_effort: Some(ReasoningEffort::Low),
                developer_instructions: None,
            },
        };
        session
            .update_settings(thread_settings::prepare_update(
                ThreadSettingsOverrides {
                    collaboration_mode: Some(initial.clone()),
                    ..Default::default()
                },
                &session.services.selected_capability_roots,
            ))
            .await
            .expect("set initial model and effort");
        let prepared =
            PreparedTurnInputSettings::prepare(&session, requested, TurnStartOptions::default())
                .await
                .expect("prepare partial protocol update");
        session
            .update_settings(thread_settings::prepare_update(
                intervening,
                &session.services.selected_capability_roots,
            ))
            .await
            .expect("commit intervening settings");

        let turn_context = prepared
            .apply_started(
                &session,
                "sparse-user-start".to_string(),
                TurnStartKind::User,
            )
            .await
            .expect("apply prepared settings")
            .expect("user start is permitted");
        let expected = initial.with_updates(
            Some("gpt-5.2".to_string()),
            Some(Some(ReasoningEffort::High)),
            /*developer_instructions*/ None,
        );
        assert_eq!(session.collaboration_mode().await, expected);
        assert_eq!(turn_context.collaboration_mode(), expected);
        assert_eq!(
            turn_context.initial_settings.selected_collaboration_mode(),
            &expected
        );
        assert!(Arc::ptr_eq(
            &turn_context.initial_settings.model_info,
            turn_context.model_info(),
        ));
    }
}

#[tokio::test]
async fn automatic_admission_uses_current_candidate_after_plan_preview() {
    let (session, _turn_context, _rx) = make_session_and_context_with_rx().await;
    let default_mode = session.collaboration_mode().await;
    let mut plan_mode = default_mode.clone();
    plan_mode.mode = ModeKind::Plan;
    session
        .update_settings(thread_settings::prepare_update(
            ThreadSettingsOverrides {
                collaboration_mode: Some(plan_mode),
                ..Default::default()
            },
            &session.services.selected_capability_roots,
        ))
        .await
        .expect("enter Plan after the initial admission check");
    let prepared = PreparedTurnInputSettings::prepare(
        &session,
        ThreadSettingsOverrides {
            effort: Some(Some(ReasoningEffort::High)),
            ..Default::default()
        },
        TurnStartOptions::default(),
    )
    .await
    .expect("validate the patch while the preview is Plan");
    session
        .update_settings(thread_settings::prepare_update(
            ThreadSettingsOverrides {
                collaboration_mode: Some(default_mode.clone()),
                ..Default::default()
            },
            &session.services.selected_capability_roots,
        ))
        .await
        .expect("leave Plan before atomic admission");

    let turn_context = prepared
        .apply_started(
            &session,
            "automatic-after-plan-preview".to_string(),
            TurnStartKind::Automatic,
        )
        .await
        .expect("automatic admission should succeed")
        .expect("current and proposed modes are both Default");
    let expected = default_mode.with_updates(
        /*model*/ None,
        Some(Some(ReasoningEffort::High)),
        /*developer_instructions*/ None,
    );
    assert_eq!(session.collaboration_mode().await, expected);
    assert_eq!(turn_context.collaboration_mode(), expected);
    assert_eq!(
        turn_context.initial_settings.selected_collaboration_mode(),
        &expected
    );
}

#[tokio::test]
async fn automatic_admission_rechecks_plan_mode_without_committing_sparse_settings() {
    struct ConfigRecorder(Arc<std::sync::Mutex<Vec<(AskForApproval, ApprovalsReviewer)>>>);

    impl codex_extension_api::ConfigContributor<crate::config::Config> for ConfigRecorder {
        fn on_config_changed(
            &self,
            _session_store: &codex_extension_api::ExtensionData,
            _thread_store: &codex_extension_api::ExtensionData,
            _previous_config: &crate::config::Config,
            new_config: &crate::config::Config,
        ) {
            self.0.lock().expect("config records lock").push((
                new_config.permissions.approval_policy.value(),
                new_config.approvals_reviewer,
            ));
        }
    }

    let (mut session, _turn_context, rx) = make_session_and_context_with_rx().await;
    let records = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut extensions =
        codex_extension_api::ExtensionRegistryBuilder::<crate::config::Config>::new();
    extensions.config_contributor(Arc::new(ConfigRecorder(Arc::clone(&records))));
    Arc::get_mut(&mut session)
        .expect("unique test session")
        .services
        .extensions = Arc::new(extensions.build());
    {
        let mut state = session.state.lock().await;
        let settings = Arc::make_mut(&mut state.session_configuration.step_settings);
        settings.approval_policy = Constrained::allow_any(AskForApproval::OnRequest);
        settings.approvals_reviewer = ApprovalsReviewer::User;
    }
    let original_environments = session.services.turn_environments.selections();
    let workspace = tempfile::tempdir().expect("create proposed workspace");
    let proposed_environments = local_selections(
        AbsolutePathBuf::try_from(workspace.path()).expect("absolute workspace path"),
    );
    assert_ne!(original_environments, proposed_environments.environments);
    let default_mode = session.collaboration_mode().await;
    let overrides = ThreadSettingsOverrides {
        model: Some("automatic-model-must-not-be-applied".to_string()),
        service_tier: Some(Some(ServiceTier::Fast.request_value().to_string())),
        environments: Some(proposed_environments.clone().into_requests()),
        approval_policy: Some(AskForApproval::Never),
        approvals_reviewer: Some(ApprovalsReviewer::AutoReview),
        ..Default::default()
    };
    let default_override = ThreadSettingsOverrides {
        collaboration_mode: Some(default_mode.clone()),
        ..overrides.clone()
    };
    let prepared = PreparedTurnInputSettings::prepare(
        &session,
        overrides.clone(),
        TurnStartOptions::default(),
    )
    .await
    .expect("sparse settings should preview successfully");
    let prepared_default =
        PreparedTurnInputSettings::prepare(&session, default_override, TurnStartOptions::default())
            .await
            .expect("Default replacement should preview successfully");

    // Another settings writer changes the effective mode after preview. The
    // sparse patch must not commit in Plan, and a full Default replacement
    // must not let automatic work escape the now-current Plan configuration.
    let mut collaboration_mode = default_mode;
    collaboration_mode.mode = ModeKind::Plan;
    session
        .update_settings(SessionSettingsUpdate {
            step_settings: StepSettingsUpdate {
                collaboration_mode: Some(collaboration_mode),
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .expect("Plan mode should be allowed for explicit settings updates");
    let desired_settings = session.thread_settings_snapshot().await;
    records.lock().expect("config records lock").clear();
    // Keep the existing refresh worker from consuming invalidation while the
    // rejection and its positive control inspect MCP's dirty state.
    let _mcp_refresh = session
        .mcp_refresh
        .acquire("test")
        .await
        .expect("acquire MCP refresh gate");
    session.mcp_refresh.take_pending();
    assert!(!session.mcp_refresh.is_pending());

    for (submission_id, prepared) in [
        ("automatic-after-preview", prepared),
        ("automatic-default-after-preview", prepared_default),
    ] {
        let outcome = prepared
            .apply_started(
                &session,
                submission_id.to_string(),
                TurnStartKind::Automatic,
            )
            .await
            .expect("automatic admission should return a typed rejection");
        assert!(outcome.is_none());
        assert_eq!(session.thread_settings_snapshot().await, desired_settings);
        assert!(session.active_turn.lock().await.is_none());
        assert_eq!(
            session.services.turn_environments.selections(),
            original_environments
        );
        assert!(!session.mcp_refresh.is_pending());
        assert_eq!(*records.lock().expect("config records lock"), Vec::new());
        while let Ok(event) = rx.try_recv() {
            assert_ne!(event.id, submission_id);
        }
    }

    assert_eq!(
        session
            .input_queue
            .get_pending_input(&session.active_turn)
            .await,
        Vec::<InputQueueEntry>::new()
    );

    // The rejected candidate is valid and would have real runtime effects if
    // accepted by an ordinary settings update.
    session
        .update_settings(thread_settings::prepare_update(
            overrides,
            &session.services.selected_capability_roots,
        ))
        .await
        .expect("explicit settings update accepts the same patch");
    assert_eq!(
        session.configured_environment_selections().await,
        proposed_environments.environments
    );
    assert!(session.mcp_refresh.is_pending());
    assert_eq!(
        *records.lock().expect("config records lock"),
        vec![(AskForApproval::Never, ApprovalsReviewer::AutoReview)]
    );
}

#[test_case(TurnStartKind::User; "ordinary constructor")]
#[test_case(TurnStartKind::Automatic; "conditional constructor")]
#[tokio::test]
async fn admission_revalidates_constraints_before_committing(kind: TurnStartKind) {
    let (session, _turn_context, rx) = make_session_and_context_with_rx().await;
    {
        let mut state = session.state.lock().await;
        Arc::make_mut(&mut state.session_configuration.step_settings).approval_policy =
            Constrained::allow_any(AskForApproval::OnRequest);
    }
    let prepared = PreparedTurnInputSettings::prepare(
        &session,
        ThreadSettingsOverrides {
            approval_policy: Some(AskForApproval::Never),
            service_tier: Some(Some(ServiceTier::Fast.request_value().to_string())),
            ..Default::default()
        },
        TurnStartOptions::default(),
    )
    .await
    .expect("approval-policy edit should initially be valid");

    let approval_policy = Constrained::allow_only(AskForApproval::OnRequest);
    let expected_message = CodexErr::InvalidRequest(
        approval_policy
            .can_set(&AskForApproval::Never)
            .expect_err("new constraint must reject the prepared edit")
            .to_string(),
    )
    .to_string();
    {
        let mut state = session.state.lock().await;
        Arc::make_mut(&mut state.session_configuration.step_settings).approval_policy =
            approval_policy;
    }
    let desired_settings = session.thread_settings_snapshot().await;
    let submission_id = "constraints-after-preview";
    let result = prepared
        .apply_started(&session, submission_id.to_string(), kind)
        .await;
    let Err(error) = result else {
        panic!("commit-time constraint failure must return InvalidRequest");
    };
    let CodexErrorDetails::InvalidRequest(message) = error.details() else {
        panic!("unexpected commit-time error: {error}");
    };
    assert_eq!(message, &expected_message);
    let errors: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok())
        .filter(|event| event.id == submission_id)
        .map(|event| match event.msg {
            EventMsg::Error(error) => error,
            other => panic!("unexpected rejected-turn event: {other:?}"),
        })
        .collect();
    assert_eq!(
        errors,
        vec![ErrorEvent {
            misalignment: None,
            message: expected_message,
            codex_error_info: Some(CodexErrorInfo::BadRequest),
        }]
    );
    assert_eq!(session.thread_settings_snapshot().await, desired_settings);
    assert!(session.active_turn.lock().await.is_none());
    assert_eq!(
        session
            .input_queue
            .get_pending_input(&session.active_turn)
            .await,
        Vec::<InputQueueEntry>::new()
    );
}

#[tokio::test]
async fn start_only_accepts_user_input_in_plan_mode() {
    let (session, _turn_context, _rx) = make_session_and_context_with_rx().await;
    let mut collaboration_mode = session.collaboration_mode().await;
    collaboration_mode.mode = ModeKind::Plan;
    {
        let mut state = session.state.lock().await;
        Arc::make_mut(&mut state.session_configuration.step_settings).collaboration_mode =
            collaboration_mode;
        state.merge_connector_selection(["calendar".to_string()]);
    }

    let submission = submit_start_only(
        &session,
        SubmittedTurnInput::UserInput {
            content: vec![ResolvedUserInput::text("queued user input".to_string())],
            client_id: Some("queued-user-message".to_string()),
        },
    )
    .await;
    assert!(matches!(submission, TurnInputSubmission::Started { .. }));
    assert!(
        session
            .state
            .lock()
            .await
            .get_connector_selection()
            .is_empty()
    );

    session.abort_all_tasks(TurnAbortReason::Interrupted).await;
}

#[tokio::test]
async fn start_only_rejects_empty_user_input_in_plan_mode() {
    let (session, _turn_context, _rx) = make_session_and_context_with_rx().await;
    let mut collaboration_mode = session.collaboration_mode().await;
    collaboration_mode.mode = ModeKind::Plan;
    {
        let mut state = session.state.lock().await;
        Arc::make_mut(&mut state.session_configuration.step_settings).collaboration_mode =
            collaboration_mode;
    }

    let submission = submit_start_only(
        &session,
        SubmittedTurnInput::UserInput {
            content: Vec::new(),
            client_id: Some("empty-queued-user-message".to_string()),
        },
    )
    .await;

    assert_eq!(
        TurnInputSubmission::NotSubmitted {
            reason: NotSubmittedReason::PlanMode,
        },
        submission
    );
    assert!(session.active_turn.lock().await.is_none());
}

#[tokio::test]
async fn start_only_rejects_pending_trigger_turn_without_injecting() {
    let (session, _turn_context, _rx) = make_session_and_context_with_rx().await;
    {
        let mut state = session.state.lock().await;
        Arc::make_mut(&mut state.session_configuration.step_settings)
            .collaboration_mode
            .mode = ModeKind::Plan;
    }
    session.input_queue.enqueue_mailbox_communication(
        InterAgentCommunication::new(
            AgentPath::root(),
            AgentPath::root(),
            Vec::new(),
            "pending trigger".to_string(),
            /*trigger_turn*/ true,
        )
        .into(),
        Default::default(),
    );

    let submission = submit_start_only(
        &session,
        SubmittedTurnInput::ResponseItem(user_message("synthetic idle input")),
    )
    .await;

    assert_eq!(
        TurnInputSubmission::NotSubmitted {
            reason: NotSubmittedReason::PendingTriggerTurn,
        },
        submission
    );
    assert!(session.active_turn.lock().await.is_none());
    assert!(session.input_queue.has_trigger_turn_mailbox_items());
    assert_eq!(session.collaboration_mode().await.mode, ModeKind::Plan);
}

/// Queue-only agent mail respects stop, Plan mode, and inherited child configuration.
#[test_case(SessionSource::Exec, true, ModeKind::Default; "interrupted_root")]
#[test_case(SessionSource::Exec, false, ModeKind::Plan; "plan_root")]
#[test_case(SessionSource::SubAgent(SubAgentSource::Review), false, ModeKind::Default; "inherited_child_flag")]
#[tokio::test]
async fn agent_message_wake_reservation_preserves_existing_boundaries(
    source: SessionSource,
    interrupted: bool,
    mode: ModeKind,
) {
    let (mut session, _turn_context) = make_session_and_context().await;
    session
        .features
        .enable(Feature::WakeOnAgentMessages)
        .expect("enable agent-message wakes");
    {
        let mut state = session.state.lock().await;
        state.session_configuration.session_source = source;
        Arc::make_mut(&mut state.session_configuration.step_settings)
            .collaboration_mode
            .mode = mode;
    }
    if interrupted {
        session.mark_interrupted();
    }
    assert_leaves_worker_mail_queued(&Arc::new(session)).await;
}

#[tokio::test]
async fn suspension_prevents_a_wake_while_joining_the_worker() {
    let (mut session, turn, _events) = make_session_and_context_with_rx().await;
    let setup = Arc::get_mut(&mut session).expect("unique session");
    setup
        .features
        .enable(Feature::WakeOnAgentMessages)
        .expect("enable agent-message wakes");
    crate::session::tests::attach_thread_persistence(setup).await;
    session
        .spawn_task(turn, Vec::new(), NeverEndingTask::regular())
        .await;
    let cancel = session
        .active_turn
        .lock()
        .await
        .as_ref()
        .expect("active turn")
        .task()
        .expect("running task")
        .cancellation_token
        .clone();

    // Poll only until suspension has taken the task. Hold the join open while mail arrives.
    let suspension =
        crate::session::turn_suspension::suspend_turn_and_shutdown(&session, "suspend".into());
    tokio::pin!(suspension);
    tokio::select! {
        biased;
        () = cancel.cancelled() => {}
        result = &mut suspension => panic!("suspension ended before joining the worker: {result:?}"),
    }
    assert_leaves_worker_mail_queued(&session).await;
    suspension.await.expect("finish suspension");
}

#[tokio::test]
async fn shutdown_prevents_a_late_idle_wake() {
    let (mut session, _turn_context) = make_session_and_context().await;
    session
        .features
        .enable(Feature::WakeOnAgentMessages)
        .expect("enable agent-message wakes");
    let session = Arc::new(session);
    crate::session::handlers::shutdown_session_runtime(&session).await;
    assert_leaves_worker_mail_queued(&session).await;
}

async fn assert_leaves_worker_mail_queued(session: &Arc<Session>) {
    let communication = InterAgentCommunication::new(
        AgentPath::try_from("/root/worker").expect("valid worker path"),
        AgentPath::root(),
        Vec::new(),
        "late worker update".to_string(),
        /*trigger_turn*/ false,
    );
    session
        .input_queue
        .enqueue_mailbox_communication(communication.clone().into(), Default::default());

    assert!(session.reserve_pending_work_turn().await.is_none());
    assert!(session.active_turn.lock().await.is_none());
    assert_eq!(
        session.input_queue.drain_mailbox_input_items(),
        vec![TurnInput::InterAgentCommunication(communication.into())]
    );
}

#[tokio::test]
async fn steer_only_requires_active_turn() {
    let (session, _turn_context, _rx) = make_session_and_context_with_rx().await;
    let submission = submit_steer_only(
        &session,
        vec![ResolvedUserInput::text("steer".to_string())],
        "missing-turn-id",
    )
    .await;

    assert_eq!(
        TurnInputSubmission::NotSubmitted {
            reason: NotSubmittedReason::NoActiveTurn,
        },
        submission
    );
}

#[tokio::test]
async fn steer_only_enforces_expected_turn_id() {
    let (session, turn_context, _rx) = make_session_and_context_with_rx().await;
    turn_context
        .turn_metadata_state
        .set_turn_trigger("composer".to_string());
    session
        .spawn_task(
            Arc::clone(&turn_context),
            vec![TurnInput::UserInput {
                metadata: Default::default(),
                content: vec![ResolvedUserInput::text("hello".to_string())],
                client_id: None,
            }],
            NeverEndingTask {
                kind: TaskKind::Regular,
                listen_to_cancellation_token: false,
            },
        )
        .await;

    let submission = submit_steer_only(
        &session,
        vec![ResolvedUserInput::text("steer".to_string())],
        "different-turn-id",
    )
    .await;
    assert_eq!(
        TurnInputSubmission::NotSubmitted {
            reason: NotSubmittedReason::ExpectedTurnMismatch {
                expected: "different-turn-id".to_string(),
                actual: turn_context.sub_id.clone(),
            },
        },
        submission
    );

    let output: ResponseItem = serde_json::from_value(serde_json::json!({
        "type": "function_call_output",
        "name": "send_message_to_thread",
        "output": "delegated work",
    }))
    .expect("valid standalone output");

    let request = TurnInputRequest::new(SubmittedTurnInput::ResponseItem(output)).on_start(
        TurnStartOptions {
            turn_trigger: Some("automation_cron_scheduled".to_string()),
            ..Default::default()
        },
    );
    let submission = handle(
        &session,
        request,
        TurnInputMode::StartOrSteer,
        "test-submission".to_string(),
    )
    .await
    .expect("standalone output should steer the active turn");

    assert_eq!(
        submission,
        TurnInputSubmission::Steered {
            root_turn_id: turn_context.sub_id.clone(),
            turn_id: turn_context.sub_id.clone()
        }
    );
    assert_eq!(
        turn_context
            .turn_metadata_state
            .current_turn_trigger()
            .as_deref(),
        Some("composer")
    );
    assert_eq!(
        session
            .subscribe_input_activity(|turn| turn.same_execution(&turn_context))
            .await
            .1,
        Some(crate::session::input_queue::InputQueueActivity::Steer)
    );
}

#[tokio::test]
async fn rejects_non_regular_turns() {
    for (task_kind, turn_kind) in [
        (TaskKind::Review, NonSteerableTurnKind::Review),
        (TaskKind::Compact, NonSteerableTurnKind::Compact),
    ] {
        let (session, incoming_turn_context, _rx) = make_session_and_context_with_rx().await;
        incoming_turn_context
            .turn_metadata_state
            .set_root_turn_id("incoming-root".to_string());
        let turn_context = session
            .new_turn_with_default_settings("turn".to_string(), Default::default())
            .await;
        turn_context
            .turn_metadata_state
            .set_root_turn_id("active-root".to_string());
        session
            .spawn_task(
                Arc::clone(&turn_context),
                vec![TurnInput::UserInput {
                    metadata: Default::default(),
                    content: vec![ResolvedUserInput::text("hello".to_string())],
                    client_id: None,
                }],
                NeverEndingTask {
                    kind: task_kind,
                    listen_to_cancellation_token: true,
                },
            )
            .await;

        let steer_input = vec![ResolvedUserInput::text("steer".to_string())];
        let steer_submission = submit_steer_only(&session, steer_input.clone(), "turn").await;
        assert_eq!(
            TurnInputSubmission::NotSubmitted {
                reason: NotSubmittedReason::ActiveTurnNotSteerable { turn_kind },
            },
            steer_submission
        );
        let start_or_steer_submission = handle(
            &session,
            TurnInputRequest::user_input(steer_input),
            TurnInputMode::StartOrSteer,
            "test-submission".to_string(),
        )
        .await
        .expect("start-or-steer submission should be valid");
        assert_eq!(
            TurnInputSubmission::NotSubmitted {
                reason: NotSubmittedReason::ActiveTurnNotSteerable { turn_kind },
            },
            start_or_steer_submission
        );
        assert_eq!(
            turn_context.turn_metadata_state.root_turn_id().as_deref(),
            Some("active-root")
        );

        session.abort_all_tasks(TurnAbortReason::Interrupted).await;
    }
}

#[test_case("automation_heartbeat_scheduled", None, UserInputOrigin::User; "human")]
#[test_case("composer", Some("automation_heartbeat_scheduled"), UserInputOrigin::Heartbeat; "scheduled")]
#[tokio::test]
async fn steer_preserves_request_origin(
    active_trigger: &str,
    request_trigger: Option<&str>,
    origin: UserInputOrigin,
) {
    let (session, turn_context, _rx) = make_session_and_context_with_rx().await;
    turn_context
        .turn_metadata_state
        .set_turn_trigger(active_trigger.to_owned());
    session
        .spawn_task(
            Arc::clone(&turn_context),
            Vec::new(),
            NeverEndingTask {
                kind: TaskKind::Regular,
                listen_to_cancellation_token: false,
            },
        )
        .await;
    let content = vec![ResolvedUserInput::text(
        "Create the worktree now.".to_owned(),
    )];
    handle(
        &session,
        TurnInputRequest::user_input(content.clone()).on_start(TurnStartOptions {
            turn_trigger: request_trigger.map(str::to_owned),
            ..Default::default()
        }),
        TurnInputMode::Steer {
            expected_turn_id: turn_context.sub_id.clone(),
        },
        "steer-submission".to_owned(),
    )
    .await
    .unwrap();
    let pending = session
        .input_queue
        .get_pending_input(&session.active_turn)
        .await
        .into_iter()
        .map(|entry| entry.input)
        .collect::<Vec<_>>();
    assert_eq!(
        pending,
        vec![TurnInput::UserInput {
            content,
            client_id: None,
            metadata: crate::session::UserInputMetadata {
                acceptance_order: Some(0),
                origin,
                native_realtime_origin: NativeRealtimeOrigin::Typed,
                ..Default::default()
            },
        }]
    );
    session.abort_all_tasks(TurnAbortReason::Interrupted).await;
}

/// Request metadata can never claim someone else's voice session or make an unbound voice handoff typed.
#[test]
fn native_realtime_origin_is_derived_from_host_admission() {
    let origin = |trigger: Option<&str>, admission| {
        let mut request = TurnInputRequest::user_input(Vec::new());
        request.start.turn_trigger = trigger.map(str::to_owned);
        request.user_input_extension_data.insert(
            "native_realtime_origin".to_owned(),
            serde_json::json!({"kind": "voice", "media_call_id": "forged"}),
        );
        take_input_metadata(&mut request, admission).native_realtime_origin
    };
    assert_eq!(
        origin(/*trigger*/ None, /*admission*/ None),
        NativeRealtimeOrigin::Typed
    );
    assert_eq!(
        origin(Some("realtime"), /*admission*/ None),
        NativeRealtimeOrigin::Ambiguous
    );
    for media_call_id in [Some("invalid/session_a"), None] {
        let admission = RealtimeAdmission {
            handoff_id: None,
            media_call_id,
        };
        assert_eq!(
            origin(Some("realtime"), Some(admission)),
            NativeRealtimeOrigin::Ambiguous
        );
    }
}

#[test]
fn native_realtime_origin_is_not_restored_from_queued_input() {
    let metadata = UserInputMetadata {
        native_realtime_origin: NativeRealtimeOrigin::Voice {
            media_call_id: "rtc_original".into(),
        },
        ..Default::default()
    };
    let mut queued = serde_json::to_value(metadata).unwrap();
    assert!(!queued.to_string().contains("rtc_original"));
    queued["native_realtime_origin"] =
        serde_json::json!({"kind":"voice", "media_call_id":"rtc_forged"});
    let restored: UserInputMetadata = serde_json::from_value(queued).unwrap();
    assert_eq!(
        restored.native_realtime_origin,
        NativeRealtimeOrigin::Ambiguous
    );
}

#[test]
fn dictation_metadata_is_captured_per_input_and_removed_from_responses() {
    use std::collections::HashMap;

    let mut request = TurnInputRequest::user_input(Vec::new())
        .with_responses_metadata(Some(HashMap::from([
            ("source".to_owned(), "codex".to_owned()),
            ("codex_app_used_dictation".to_owned(), "true".to_owned()),
        ])))
        .with_responses_metadata_patch(Some(HashMap::from([(
            "codex_app_used_dictation".to_owned(),
            "false".to_owned(),
        )])));
    assert_eq!(
        take_input_metadata(&mut request, /*realtime_admission*/ None).used_dictation,
        Some(false)
    );
    assert_eq!(
        request.responsesapi_client_metadata.replacement,
        Some(HashMap::from([("source".to_owned(), "codex".to_owned())]))
    );
    assert_eq!(
        request.responsesapi_client_metadata.patch,
        Some(HashMap::new())
    );
}

#[tokio::test]
async fn scored_prompt_keeps_its_submission_item_id() {
    let (session, turn, events) = make_session_and_context_with_rx().await;
    session
        .spawn_task(
            Arc::clone(&turn),
            Vec::new(),
            NeverEndingTask {
                kind: TaskKind::Regular,
                listen_to_cancellation_token: false,
            },
        )
        .await;
    let first = Uuid::new_v4();
    let second = Uuid::new_v4();
    // A legacy steer can present the same UI client ID as an admitted steer.
    for id in [Some(first), None, Some(second)] {
        let mut request = TurnInputRequest::new(SubmittedTurnInput::UserInput {
            content: vec![ResolvedUserInput::text("identical input".into())],
            client_id: Some("same-client-id".into()),
        });
        request.user_item_uuid = id;
        handle(
            &session,
            request,
            TurnInputMode::Steer {
                expected_turn_id: turn.sub_id.clone(),
            },
            Uuid::now_v7().to_string(),
        )
        .await
        .unwrap();
    }
    let pending = session
        .input_queue
        .get_pending_input(&session.active_turn)
        .await;
    for input in pending {
        let TurnInput::UserInput {
            content,
            client_id,
            metadata,
        } = input.input
        else {
            panic!("expected admitted user input");
        };
        session
            .record_user_prompt_and_emit_turn_item(
                &turn,
                turn.model_info(),
                &content,
                client_id,
                metadata,
                codex_thread_store::PersistContext::Standard,
            )
            .await
            .expect("record user input");
    }
    let history = session.clone_history().await;
    let ids: Vec<_> = history
        .raw_items()
        .filter_map(|item| {
            if let ResponseItem::Message { role, id, .. } = item
                && role == "user"
            {
                id.as_ref().map(ToString::to_string)
            } else {
                None
            }
        })
        .collect();
    assert_eq!(ids.len(), 3);
    assert_eq!(ids[0], format!("msg_input_{first}"));
    assert!(!ids[1].starts_with("msg_input_"));
    assert_eq!(ids[2], format!("msg_input_{second}"));
    let ui_ids = std::iter::from_fn(|| events.try_recv().ok())
        .filter_map(|event| match event.msg {
            codex_protocol::protocol::EventMsg::ItemCompleted(event) => {
                let item = codex_app_server_protocol::ThreadItemPayload::from(event.item);
                if let codex_app_server_protocol::ThreadItemPayload::UserMessage {
                    id,
                    client_id,
                    ..
                } = item
                {
                    assert_eq!(client_id.as_deref(), Some("same-client-id"));
                    return Some(id);
                }
                None
            }
            _ => None,
        })
        .collect::<std::collections::HashSet<_>>();
    assert_eq!(ui_ids.len(), 3);
    session.abort_all_tasks(TurnAbortReason::Interrupted).await;
}
