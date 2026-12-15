use super::*;
use crate::config::Constrained;
use crate::exec_policy::ExecPolicyManager;
use crate::guardian::GUARDIAN_REVIEWER_NAME;
use crate::plugins::plugins_manager_for_config;
use crate::sandboxing::SandboxPermissions;
use crate::session::step_context::StepContext;
use crate::session::tests::update_turn_settings_for_test;
use crate::session::turn_context::NewTurnContextOptions;
use crate::test_support::models_manager_with_provider;
use crate::tools::context::ToolCallSource;
use crate::tools::context::ToolOutput;
use crate::tools::context::ToolPayload;
use crate::tools::handlers::PreparedPermissionRequest;
use crate::tools::orchestrator::ToolOrchestrator;
use crate::tools::sandboxing::Approvable;
use crate::tools::sandboxing::ApprovalAction;
use crate::tools::sandboxing::ExecApprovalRequirement;
use crate::tools::sandboxing::SandboxAttempt;
use crate::tools::sandboxing::Sandboxable;
use crate::tools::sandboxing::ToolCtx;
use crate::tools::sandboxing::ToolError;
use crate::tools::sandboxing::ToolRuntime;
use crate::turn_diff_tracker::TurnDiffTracker;
use codex_config::ConfigLayerEntry;
use codex_config::ConfigLayerSource;
use codex_config::ConfigRequirements;
use codex_config::ConfigRequirementsToml;
use codex_exec_server::EnvironmentManager;
use codex_execpolicy::Decision;
use codex_execpolicy::Evaluation;
use codex_execpolicy::Policy;
use codex_execpolicy::RuleMatch;
use codex_features::Feature;
use codex_model_provider::create_model_provider;
use codex_network_proxy::NetworkDecision;
use codex_network_proxy::NetworkDecisionSource;
use codex_network_proxy::NetworkPolicyDecision;
use codex_network_proxy::NetworkPolicyRequest;
use codex_network_proxy::NetworkProtocol;
use codex_network_proxy::environment_policy_from_config;
use codex_protocol::config_types::ApprovalsReviewer;
use codex_protocol::error::SandboxErr;
use codex_protocol::models::AdditionalPermissionProfile as PermissionProfile;
use codex_protocol::models::ContentItemKind;
use codex_protocol::models::ImageReference;
use codex_protocol::models::NetworkPermissions;
use codex_protocol::models::ResponseInputItem;
use codex_protocol::network_policy::NetworkPolicyDecisionPayload;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::request_permissions::PermissionGrantScope;
use codex_protocol::request_permissions::RequestPermissionProfile;
use codex_protocol::request_permissions::RequestPermissionsResponse;
use core_test_support::PathExt;
use core_test_support::TempDirExt;
use core_test_support::codex_linux_sandbox_exe_or_skip;
use core_test_support::responses::ev_assistant_message;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_response_created;
use core_test_support::responses::mount_response_once;
use core_test_support::responses::mount_sse_once;
use core_test_support::responses::mount_sse_sequence;
use core_test_support::responses::sse;
use core_test_support::responses::sse_response;
use core_test_support::responses::start_mock_server;
use futures::FutureExt;
use pretty_assertions::assert_eq;
use std::fs;
use std::sync::Arc;
use std::time::Duration;
use tempfile::tempdir;
use test_case::test_case;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

#[tokio::test]
async fn guardian_saves_forwarded_user_instructions_after_interruption() -> anyhow::Result<()> {
    let (mut session, turn) = make_session_and_context().await;
    let path = attach_thread_persistence(&mut session).await;
    session.preserve_review_writes = true;
    let instructions = codex_history::SenderUserMessages {
        receiver_turn_id: turn.sub_id.clone(),
        receiver_message_id: "delivery".to_owned(),
        text: "Stop the release.".to_owned(),
    };
    let delivery = ResponseItemEnvelope {
        item: serde_json::from_value(json!({
            "type": "function_call_output", "id": "delivery",
            "name": "send_message_to_thread", "namespace": "codex_app", "output": "Inspect."
        }))?,
        metadata: Some(CodexHarnessMetadata {
            sender_user_messages: Some(Box::new(instructions.clone())),
            ..Default::default()
        }),
    };

    // Block the writer, then drop the turn's future once it hands off the append.
    let live = session.live_thread().unwrap();
    let flush = tokio::task::unconstrained(live.flush());
    tokio::pin!(flush);
    assert!(futures::poll!(&mut flush).is_pending());
    let recording = session.record_prepared_conversation_items(
        &turn,
        turn.model_info(),
        vec![delivery],
        Vec::new(),
    );
    assert!(
        tokio::task::unconstrained(recording)
            .now_or_never()
            .is_none()
    );
    flush.await?;
    session.drain_code_mode_messages().await;
    live.flush().await?;

    let history = RolloutRecorder::get_rollout_history(&path).await?;
    let saved = history
        .get_rollout_items()
        .iter()
        .find_map(|item| match item {
            RolloutItem::ResponseItem(item) => {
                item.metadata.as_ref()?.sender_user_messages.as_deref()
            }
            _ => None,
        });
    assert_eq!(saved, Some(&instructions));
    Ok(())
}

fn expect_text_output<T>(output: &T) -> String
where
    T: ToolOutput + ?Sized,
{
    let response = output.to_response_item(
        "call-guardian",
        &ToolPayload::Function {
            arguments: "{}".to_string(),
        },
    );
    match response {
        ResponseInputItem::FunctionCallOutput { output, .. }
        | ResponseInputItem::CustomToolCallOutput { output, .. } => {
            output.body.to_text().unwrap_or_default()
        }
        other => panic!("expected function output, got {other:?}"),
    }
}

async fn activate_turn_with_new_review_authority(session: &Arc<Session>) -> Arc<TurnContext> {
    let (current_turn, _) = session
        .new_turn_with_sub_id(
            "current-authority-turn".to_string(),
            SessionSettingsUpdate {
                step_settings: StepSettingsUpdate {
                    approval_policy: Some(AskForApproval::Never),
                    approvals_reviewer: Some(ApprovalsReviewer::AutoReview),
                    ..Default::default()
                },
                permission_profile: Some(codex_protocol::models::PermissionProfile::Disabled),
                ..Default::default()
            },
            NewTurnContextOptions::default(),
        )
        .await
        .expect("next turn should accept different approval authority");
    session
        .start_task(
            current_turn,
            Vec::new(),
            super::NeverEndingTask {
                kind: crate::state::TaskKind::Regular,
                listen_to_cancellation_token: true,
            },
        )
        .await;

    let (active_turn, _, _, _) = session
        .active_turn_context_and_strict_auto_review()
        .await
        .expect("next turn should have active review authority");
    assert_eq!(
        (
            active_turn.approval_policy(),
            active_turn.config.approvals_reviewer
        ),
        (AskForApproval::Never, ApprovalsReviewer::AutoReview)
    );
    active_turn
}

fn captured_step_with_user_reviewer(
    turn: &mut Arc<TurnContext>,
    admitted_policy: AskForApproval,
    captured_policy: AskForApproval,
) -> Arc<StepContext> {
    let config = Arc::make_mut(
        &mut Arc::get_mut(turn)
            .expect("turn should not be shared")
            .config,
    );
    config
        .permissions
        .approval_policy
        .set(admitted_policy)
        .expect("set admitted turn approval policy");
    config.approvals_reviewer = ApprovalsReviewer::AutoReview;

    let mut step = StepContext::for_test(Arc::clone(turn));
    let captured = Arc::get_mut(&mut step).expect("step context should not be shared");
    update_selected_settings_for_test(Arc::make_mut(&mut captured.settings), |selected| {
        selected
            .approval_policy
            .set(captured_policy)
            .expect("set captured approval policy");
        selected.approvals_reviewer = ApprovalsReviewer::User;
    });
    step
}

async fn next_exec_approval(
    events: &async_channel::Receiver<Event>,
) -> codex_protocol::protocol::ExecApprovalRequestEvent {
    timeout(Duration::from_secs(5), async {
        loop {
            if let EventMsg::ExecApprovalRequest(approval) =
                events.recv().await.expect("receive approval event").msg
            {
                break approval;
            }
        }
    })
    .await
    .expect("captured action should request user approval")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn request_permissions_routes_to_guardian_when_reviewer_is_enabled() {
    let server = start_mock_server().await;
    let guardian_request_log = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
            ev_response_created("resp-guardian"),
            ev_assistant_message(
                "msg-guardian",
                &serde_json::json!({
                    "risk_level": "low",
                    "user_authorization": "high",
                    "outcome": "allow",
                    "rationale": "The request grants narrowly scoped network access for this turn.",
                })
                .to_string(),
            ),
            ev_completed("resp-guardian"),
        ]);
            2
        ],
    )
    .await;

    let (mut session, mut turn_context_raw) = make_session_and_context().await;
    update_turn_settings_for_test(&mut turn_context_raw, |settings| {
        Arc::make_mut(&mut settings.model_info).node_repl_auto_review_required = true;
    });
    Arc::make_mut(&mut turn_context_raw.config)
        .permissions
        .approval_policy
        .set(AskForApproval::OnRequest)
        .expect("test setup should allow updating approval policy");
    let mut config = (*turn_context_raw.config).clone();
    config
        .features
        .enable(Feature::GuardianApproval)
        .expect("test setup should allow enabling guardian approvals");
    config.approvals_reviewer = ApprovalsReviewer::AutoReview;
    config.model_provider.base_url = Some(format!("{}/v1", server.uri()));
    let config = Arc::new(config);
    let models_manager = models_manager_with_provider(
        config.codex_home.to_path_buf(),
        Arc::clone(&session.services.auth_manager),
        config.model_provider.clone(),
    );
    session.services.models_manager = models_manager;
    crate::guardian::test_host::install(&session, &config);
    turn_context_raw.config = Arc::clone(&config);
    turn_context_raw.provider = create_model_provider(
        config.model_provider.clone(),
        turn_context_raw.auth_manager.clone(),
    );
    let image_url = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";
    let evidence = session
        .services
        .thread_extension_data
        .get_or_init(crate::context::NodeReplReviewEvidence::default);
    let image = UserInput::Image {
        image: ImageReference::Inline {
            image_url: image_url.to_string(),
        },
        detail: None,
    };
    evidence.record("js", "cell", "image", vec![image]);
    let session = Arc::new(session);
    let turn_context = Arc::new(turn_context_raw);
    session
        .start_task(
            Arc::clone(&turn_context),
            Vec::new(),
            super::NeverEndingTask {
                kind: crate::state::TaskKind::Regular,
                listen_to_cancellation_token: true,
            },
        )
        .await;
    let step_context = StepContext::for_test(Arc::clone(&turn_context));

    let requested_permissions = RequestPermissionProfile {
        network: Some(NetworkPermissions {
            enabled: Some(true),
        }),
        ..RequestPermissionProfile::default()
    };
    let environment = turn_context
        .initial_environments
        .resolve_env(/*target*/ None)
        .expect("default environment")
        .selection();
    let response = tokio::time::timeout(
        Duration::from_secs(45),
        session.request_permissions_for_environment(
            &step_context,
            "perm-call-1".to_string(),
            PreparedPermissionRequest {
                environment_id: environment.environment_id.clone(),
                reason: Some("need network".to_string()),
                permissions: requested_permissions.clone(),
            },
            CancellationToken::new(),
        ),
    )
    .await
    .expect("request_permissions should not wait for a client approval");

    assert_eq!(
        response,
        Some(RequestPermissionsResponse {
            permissions: requested_permissions.clone(),
            scope: PermissionGrantScope::Turn,
            strict_auto_review: false,
        })
    );
    let second_response = session
        .request_permissions_for_environment(
            &step_context,
            "perm-call-2".to_string(),
            PreparedPermissionRequest {
                environment_id: environment.environment_id,
                reason: Some("need network".to_string()),
                permissions: requested_permissions.clone(),
            },
            CancellationToken::new(),
        )
        .await;
    assert_eq!(second_response, response);
    assert_eq!(
        turn_context.granted_permissions(codex_exec_server::LOCAL_ENVIRONMENT_ID),
        Some(requested_permissions.into())
    );

    let guardian_requests = guardian_request_log.requests();
    assert_eq!(guardian_requests.len(), 2);
    let guardian_request = &guardian_requests[0];
    assert_eq!(guardian_request.path(), "/v1/responses");
    for request in &guardian_requests {
        assert_eq!(request.message_input_image_urls("user"), [image_url]);
    }
    assert!(guardian_request.body_contains_text("request_permissions"));
    assert!(guardian_request.body_contains_text("need network"));
}

#[tokio::test]
async fn request_permissions_uses_issuing_step_policy_and_reviewer() {
    let server = start_mock_server().await;
    let guardian_requests = mount_sse_once(
        &server,
        sse(vec![
            ev_assistant_message("guardian", r#"{"outcome":"allow"}"#),
            ev_completed("guardian-review"),
        ]),
    )
    .await;
    let (session, turn, _) = make_session_and_context_with_auth_and_config_and_rx(
        CodexAuth::from_api_key("Test API Key"),
        Vec::new(),
        |config| {
            config.permissions.approval_policy = Constrained::allow_any(AskForApproval::Never);
            config.approvals_reviewer = ApprovalsReviewer::User;
            config.model_provider.base_url = Some(format!("{}/v1", server.uri()));
            config.model_provider.supports_websockets = false;
            config
                .features
                .enable(Feature::GuardianApproval)
                .expect("enable Guardian");
        },
    )
    .await;
    *session.active_turn.lock().await = Some(ActiveTurn::default());
    let mut step = StepContext::for_test(turn);
    let captured = Arc::get_mut(&mut step).expect("unshared step");
    // The issuing step differs from the admitted Never/User turn.
    update_selected_settings_for_test(Arc::make_mut(&mut captured.settings), |selected| {
        selected
            .approval_policy
            .set(AskForApproval::OnRequest)
            .expect("set step policy");
        selected.approvals_reviewer = ApprovalsReviewer::AutoReview;
    });
    let permissions = RequestPermissionProfile {
        network: Some(NetworkPermissions {
            enabled: Some(true),
        }),
        ..Default::default()
    };

    let response = timeout(
        Duration::from_secs(5),
        session.request_permissions_for_environment(
            &step,
            "step-permissions".to_string(),
            PreparedPermissionRequest {
                environment_id: step
                    .environments
                    .resolve_env(/*target*/ None)
                    .expect("default environment")
                    .selection
                    .environment_id
                    .clone(),
                reason: Some("need network".to_string()),
                permissions: permissions.clone(),
            },
            CancellationToken::new(),
        ),
    )
    .await
    .expect("issuing step should route to Guardian without a user approval");

    assert_eq!(
        response,
        Some(RequestPermissionsResponse {
            permissions,
            scope: PermissionGrantScope::Turn,
            strict_auto_review: false,
        })
    );
    assert!(
        guardian_requests
            .single_request()
            .body_contains_text("request_permissions")
    );
}

#[derive(Clone, Copy)]
enum ReviewCancellationSource {
    Action,
    ParentShutdown,
}

#[test_case::test_case(ReviewCancellationSource::Action; "action")]
#[test_case::test_case(ReviewCancellationSource::ParentShutdown; "parent_shutdown")]
#[tokio::test]
async fn request_permissions_guardian_review_stops_when_cancelled(
    source: ReviewCancellationSource,
) {
    let server = start_mock_server().await;
    let _guardian_request_log = mount_response_once(
        &server,
        sse_response(sse(vec![ev_response_created("resp-guardian-delayed")]))
            .set_delay(Duration::from_secs(60)),
    )
    .await;

    let (mut session, mut turn_context, rx_event) = make_session_and_context_with_rx().await;
    let active_turn = ActiveTurn::default();
    *session.active_turn.lock().await = Some(active_turn);
    let turn_context_raw = Arc::get_mut(&mut turn_context).expect("single turn context ref");
    Arc::make_mut(&mut turn_context_raw.config)
        .permissions
        .approval_policy
        .set(AskForApproval::OnRequest)
        .expect("test setup should allow updating approval policy");
    let mut config = (*turn_context_raw.config).clone();
    config
        .features
        .enable(Feature::GuardianApproval)
        .expect("test setup should allow enabling guardian approvals");
    config.approvals_reviewer = ApprovalsReviewer::AutoReview;
    config.model_provider.base_url = Some(format!("{}/v1", server.uri()));
    let config = Arc::new(config);
    let models_manager = models_manager_with_provider(
        config.codex_home.to_path_buf(),
        Arc::clone(&session.services.auth_manager),
        config.model_provider.clone(),
    );
    Arc::get_mut(&mut session)
        .expect("single session ref")
        .services
        .models_manager = models_manager;
    crate::guardian::test_host::install(&session, &config);
    turn_context_raw.config = Arc::clone(&config);
    turn_context_raw.provider = create_model_provider(
        config.model_provider.clone(),
        turn_context_raw.auth_manager.clone(),
    );

    let requested_permissions = RequestPermissionProfile {
        network: Some(NetworkPermissions {
            enabled: Some(true),
        }),
        ..RequestPermissionProfile::default()
    };
    let cancellation_token = CancellationToken::new();
    let request_handle = tokio::spawn({
        let session = Arc::clone(&session);
        let turn_context = Arc::clone(&turn_context);
        let requested_permissions = requested_permissions.clone();
        let cancellation_token = cancellation_token.clone();
        async move {
            let environment = turn_context
                .initial_environments
                .resolve_env(/*target*/ None)
                .expect("default environment")
                .selection();
            session
                .request_permissions_for_environment(
                    &StepContext::for_test(Arc::clone(&turn_context)),
                    "perm-call-cancelled".to_string(),
                    PreparedPermissionRequest {
                        environment_id: environment.environment_id,
                        reason: Some("need network".to_string()),
                        permissions: requested_permissions,
                    },
                    cancellation_token,
                )
                .await
        }
    });

    timeout(Duration::from_secs(5), async {
        loop {
            let event = rx_event.recv().await.expect("event channel should be open");
            if matches!(
                event.msg,
                codex_protocol::protocol::EventMsg::GuardianAssessment(_)
            ) {
                break;
            }
        }
    })
    .await
    .expect("guardian review should start before cancellation");

    let reviewer_tasks = session
        .services
        .thread_extension_data
        .get::<codex_guardian_reviewer::ReviewerTasks>()
        .expect("reviewer tasks installed");
    match source {
        ReviewCancellationSource::Action => cancellation_token.cancel(),
        ReviewCancellationSource::ParentShutdown => reviewer_tasks.cancellation.cancel(),
    }

    let response = timeout(Duration::from_secs(5), request_handle)
        .await
        .expect("request_permissions should stop when cancelled")
        .expect("request_permissions task should not panic");
    let expected_response = match source {
        ReviewCancellationSource::Action => None,
        ReviewCancellationSource::ParentShutdown => Some(RequestPermissionsResponse {
            permissions: RequestPermissionProfile::default(),
            scope: PermissionGrantScope::Turn,
            strict_auto_review: false,
        }),
    };
    assert_eq!(response, expected_response);
    if matches!(source, ReviewCancellationSource::ParentShutdown) {
        reviewer_tasks.tasks.close();
        timeout(Duration::from_secs(5), reviewer_tasks.tasks.wait())
            .await
            .expect("parent shutdown must finish reviewer cleanup");
    }
    assert_eq!(
        turn_context.granted_permissions(codex_exec_server::LOCAL_ENVIRONMENT_ID),
        None
    );
}

#[tokio::test]
async fn guardian_allows_exec_command_additional_permissions_requests_past_policy_validation() {
    let server = start_mock_server().await;
    let _request_log = mount_sse_once(
        &server,
        sse(vec![
            ev_response_created("resp-guardian"),
            ev_assistant_message(
                "msg-guardian",
                &serde_json::json!({
                    "risk_level": "low",
                    "user_authorization": "high",
                    "outcome": "allow",
                    "rationale": "The request only widens permissions for a benign local echo command.",
                })
                .to_string(),
            ),
            ev_completed("resp-guardian"),
        ]),
    )
    .await;

    let (mut session, mut turn_context_raw) = make_session_and_context().await;
    Arc::make_mut(&mut turn_context_raw.config)
        .permissions
        .approval_policy
        .set(AskForApproval::OnRequest)
        .expect("test setup should allow updating approval policy");
    session
        .features
        .enable(Feature::ExecPermissionApprovals)
        .expect("test setup should allow enabling request permissions");
    let mut config = (*turn_context_raw.config).clone();
    config
        .permissions
        .set_permission_profile(codex_protocol::models::PermissionProfile::Disabled)
        .expect("test setup should allow disabling the permission profile");
    let TurnEnvironmentState::Ready(environment) =
        &mut turn_context_raw.initial_environments.environments[0]
    else {
        panic!("default environment should be ready");
    };
    environment.config_mut().permission_profile =
        config.permissions.permission_profile_state().snapshot();
    config.codex_linux_sandbox_exe = codex_linux_sandbox_exe_or_skip!();
    config
        .features
        .enable(Feature::GuardianApproval)
        .expect("test setup should allow enabling guardian approvals");
    config.model_provider.base_url = Some(format!("{}/v1", server.uri()));
    let config = Arc::new(config);
    let models_manager = models_manager_with_provider(
        config.codex_home.to_path_buf(),
        Arc::clone(&session.services.auth_manager),
        config.model_provider.clone(),
    );
    session.services.models_manager = models_manager;
    crate::guardian::test_host::install(&session, &config);
    turn_context_raw.config = Arc::clone(&config);
    turn_context_raw.provider = create_model_provider(
        config.model_provider.clone(),
        turn_context_raw.auth_manager.clone(),
    );
    let session = Arc::new(session);
    let turn_context = Arc::new(turn_context_raw);
    let yield_time_ms: u64 = 10_000;

    let handler = crate::tools::handlers::ExecCommandHandler::default();
    #[allow(deprecated)]
    let workdir = Some(turn_context.cwd.to_string_lossy().to_string());
    let step_context = StepContext::for_test(Arc::clone(&turn_context));
    let resp = handler
        .handle(ToolInvocation {
            session: Arc::clone(&session),
            turn: Arc::clone(&turn_context),
            step_context,
            cancellation_token: CancellationToken::new(),
            tracker: Arc::new(tokio::sync::Mutex::new(TurnDiffTracker::new())),
            call_id: "test-call".into(),
            tool_name: codex_tools::ToolName::plain("exec_command"),
            source: crate::tools::context::ToolCallSource::Direct,
            native_call: None,
            environments: Default::default(),
            payload: ToolPayload::Function {
                arguments: serde_json::json!({
                    "cmd": "echo hi",
                    "login": false,
                    "workdir": workdir,
                    "yield_time_ms": yield_time_ms,
                    "sandbox_permissions": SandboxPermissions::WithAdditionalPermissions,
                    "additional_permissions": PermissionProfile {
                        network: Some(NetworkPermissions {
                            enabled: Some(true),
                        }),
                        file_system: None,
                    },
                    "justification": Some("test"),
                })
                .to_string(),
            },
        })
        .await;

    let output = expect_text_output(&resp.expect("expected Ok result"));
    assert!(output.contains("hi"));
}

#[tokio::test]
async fn strict_auto_review_turn_grant_forces_guardian_for_exec_command_policy_skip() {
    let server = start_mock_server().await;
    let guardian_request_log = mount_sse_once(
        &server,
        sse(vec![
            ev_response_created("resp-guardian"),
            ev_assistant_message(
                "msg-guardian",
                &serde_json::json!({
                    "risk_level": "low",
                    "user_authorization": "high",
                    "outcome": "allow",
                    "rationale": "The command stays within the strict turn permission grant.",
                })
                .to_string(),
            ),
            ev_completed("resp-guardian"),
        ]),
    )
    .await;

    let (mut session, mut turn_context_raw) = make_session_and_context().await;
    session.record_granted_request_permissions_for_turn(
        &RequestPermissionsResponse {
            permissions: RequestPermissionProfile {
                network: Some(NetworkPermissions {
                    enabled: Some(true),
                }),
                ..Default::default()
            },
            scope: PermissionGrantScope::Turn,
            strict_auto_review: true,
        },
        codex_exec_server::LOCAL_ENVIRONMENT_ID,
        &turn_context_raw,
    );

    Arc::make_mut(&mut turn_context_raw.config)
        .permissions
        .approval_policy
        .set(AskForApproval::Never)
        .expect("test setup should allow updating approval policy");
    let mut config = (*turn_context_raw.config).clone();
    // Keep Never outside Full Access without requiring an OS sandbox for this routing test.
    config
        .permissions
        .set_permission_profile(codex_protocol::models::PermissionProfile::External {
            network: NetworkSandboxPolicy::Restricted,
        })
        .expect("test setup should allow external sandbox permissions");
    let TurnEnvironmentState::Ready(environment) =
        &mut turn_context_raw.initial_environments.environments[0]
    else {
        panic!("default environment should be ready");
    };
    environment.config_mut().permission_profile =
        config.permissions.permission_profile_state().snapshot();
    config.approvals_reviewer = ApprovalsReviewer::User;
    config.model_provider.base_url = Some(format!("{}/v1", server.uri()));
    let config = Arc::new(config);
    let models_manager = models_manager_with_provider(
        config.codex_home.to_path_buf(),
        Arc::clone(&session.services.auth_manager),
        config.model_provider.clone(),
    );
    session.services.models_manager = models_manager;
    crate::guardian::test_host::install(&session, &config);
    turn_context_raw.config = Arc::clone(&config);
    turn_context_raw.provider = create_model_provider(
        config.model_provider.clone(),
        turn_context_raw.auth_manager.clone(),
    );
    let session = Arc::new(session);
    let turn_context = Arc::new(turn_context_raw);
    session
        .start_task(
            Arc::clone(&turn_context),
            Vec::new(),
            super::NeverEndingTask {
                kind: crate::state::TaskKind::Regular,
                listen_to_cancellation_token: true,
            },
        )
        .await;

    let handler = crate::tools::handlers::ExecCommandHandler::default();
    #[allow(deprecated)]
    let workdir = Some(turn_context.cwd.to_string_lossy().to_string());
    let step_context = StepContext::for_test(Arc::clone(&turn_context));
    let resp = handler
        .handle(ToolInvocation {
            session: Arc::clone(&session),
            turn: Arc::clone(&turn_context),
            step_context,
            cancellation_token: CancellationToken::new(),
            tracker: Arc::new(tokio::sync::Mutex::new(TurnDiffTracker::new())),
            call_id: "strict-shell-command-call".into(),
            tool_name: codex_tools::ToolName::plain("exec_command"),
            source: ToolCallSource::Direct,
            native_call: None,
            environments: Default::default(),
            payload: ToolPayload::Function {
                arguments: serde_json::json!({
                    "cmd": "echo hi",
                    "login": false,
                    "workdir": workdir,
                    "yield_time_ms": 10_000_u64,
                })
                .to_string(),
            },
        })
        .await;

    let output = expect_text_output(&resp.expect("expected Ok result"));
    assert!(output.contains("hi"));
    let guardian_request = guardian_request_log.single_request();
    assert!(guardian_request.body_contains_text("echo hi"));
}

#[test_case(AskForApproval::Never; "policy_precheck")]
#[test_case(AskForApproval::OnRequest; "reviewer_routing")]
#[tokio::test]
async fn network_approval_uses_published_task_authority_within_same_turn(
    admitted_policy: AskForApproval,
) {
    let (session, turn, events) = make_session_and_context_with_auth_and_config_and_rx(
        CodexAuth::from_api_key("Test API Key"),
        Vec::new(),
        move |config| {
            config.permissions.approval_policy = Constrained::allow_any(admitted_policy);
            config.approvals_reviewer = ApprovalsReviewer::AutoReview;
            config
                    .permissions
                    .set_permission_profile(
                        codex_protocol::models::PermissionProfile::workspace_write(),
                    )
                    .expect("set managed permissions");
        },
    )
    .await;
    session
        .start_task(
            Arc::clone(&turn),
            Vec::new(),
            super::NeverEndingTask {
                kind: crate::state::TaskKind::Regular,
                listen_to_cancellation_token: true,
            },
        )
        .await;
    // Inject later-step authority directly while live policy changes remain gated.
    {
        let active = session.active_turn.lock().await;
        let task = active
            .as_ref()
            .expect("active turn")
            .task
            .as_ref()
            .expect("active task");
        let mut settings = task.turn_context.next_step_settings.load_full();
        update_selected_settings_for_test(Arc::make_mut(&mut settings), |selected| {
            selected
                .approval_policy
                .set(AskForApproval::OnRequest)
                .expect("update policy");
            selected.approvals_reviewer = ApprovalsReviewer::User;
        });
        task.turn_context.next_step_settings.store(settings);
    }
    let decision = session
        .services
        .network_approval
        .handle_inline_policy_request(
            Arc::clone(&session),
            NetworkPolicyRequest {
                protocol: NetworkProtocol::Http,
                host: "example.com".to_string(),
                port: 80,
                environment_id: None,
                client_addr: None,
                method: None,
                command: None,
                exec_policy_hint: None,
                execution_id: None,
                disconnect: None,
                cancellation: None,
            },
        );
    tokio::pin!(decision);
    let approval = timeout(Duration::from_secs(5), async {
        loop {
            tokio::select! {
                result = &mut decision => panic!("expected user network approval, got {result:?}"),
                event = events.recv() => {
                    match event.expect("approval event").msg {
                        EventMsg::ExecApprovalRequest(approval) => break approval,
                        EventMsg::GuardianAssessment(_) => panic!("expected the current user reviewer"),
                        _ => {}
                    }
                }
            }
        }
    })
    .await
    .expect("network approval requested");
    assert_eq!(approval.turn_id, turn.sub_id);
    session
        .notify_approval(&approval.call_id, ReviewDecision::Approved)
        .await;
    assert_eq!(
        timeout(Duration::from_secs(5), decision)
            .await
            .expect("network decision"),
        NetworkDecision::Allow
    );
    session.abort_all_tasks(TurnAbortReason::Interrupted).await;
}

#[tokio::test]
async fn delayed_exec_command_uses_its_captured_authority_after_next_turn_starts() {
    let (mut session, mut action_turn, events) = make_session_and_context_with_rx().await;
    // Windows can allow safe echo commands without prompting when its sandbox is disabled.
    let mut exec_policy = Policy::empty();
    exec_policy
        .add_prefix_rule(
            &["echo".to_string(), "captured-action-authority".to_string()],
            Decision::Prompt,
        )
        .expect("test command should require approval");
    Arc::get_mut(&mut session)
        .expect("session should not be shared")
        .services
        .exec_policy = Arc::new(ExecPolicyManager::new(Arc::new(exec_policy)));
    let step_context = captured_step_with_user_reviewer(
        &mut action_turn,
        AskForApproval::Never,
        AskForApproval::OnRequest,
    );
    let current_turn = activate_turn_with_new_review_authority(&session).await;
    assert_ne!(action_turn.sub_id, current_turn.sub_id);

    let call_id = "delayed-captured-authority-shell-command";
    let command = "echo captured-action-authority";
    let handler = crate::tools::handlers::ExecCommandHandler::default();
    let invocation = handler.handle(ToolInvocation {
        session: Arc::clone(&session),
        turn: Arc::clone(&action_turn),
        step_context,
        cancellation_token: CancellationToken::new(),
        tracker: Arc::new(tokio::sync::Mutex::new(TurnDiffTracker::new())),
        call_id: call_id.into(),
        tool_name: codex_tools::ToolName::plain("exec_command"),
        source: ToolCallSource::Direct,
        native_call: None,
        environments: Default::default(),
        payload: ToolPayload::Function {
            arguments: serde_json::json!({
                "cmd": command,
                "login": false,
                "sandbox_permissions": SandboxPermissions::RequireEscalated,
                "justification": "verify captured action authority",
            })
            .to_string(),
        },
    });
    let approve = async {
        let approval = next_exec_approval(&events).await;
        assert_eq!(approval.call_id, call_id);
        assert_eq!(approval.turn_id, action_turn.sub_id);
        assert!(approval.command.join(" ").contains(command));
        session
            .notify_approval(call_id, ReviewDecision::Approved)
            .await;
    };

    let (output, ()) = tokio::join!(invocation, approve);
    let output = output.expect("approved shell command should succeed");
    assert!(expect_text_output(output.as_ref()).contains("captured-action-authority"));
}

#[tokio::test]
async fn sandbox_denied_retry_uses_the_action_policy_and_reviewer() {
    #[derive(Default)]
    struct DeniedOnceRuntime {
        attempts: usize,
    }

    impl Approvable<TurnEnvironment> for DeniedOnceRuntime {
        fn exec_approval_requirement(
            &self,
            _request: &TurnEnvironment,
        ) -> Option<ExecApprovalRequirement> {
            Some(ExecApprovalRequirement::Skip {
                bypass_sandbox: false,
                proposed_execpolicy_amendment: None,
            })
        }

        fn approval_action(
            &self,
            request: &TurnEnvironment,
            call_id: &str,
        ) -> std::io::Result<ApprovalAction> {
            Ok(ApprovalAction::ExecCommand {
                id: call_id.to_string(),
                environment_id: codex_exec_server::LOCAL_ENVIRONMENT_ID.to_string(),
                command: vec!["echo".to_string(), "sandbox-retry".to_string()],
                hook_command: "echo sandbox-retry".to_string(),
                cwd: request.cwd().clone(),
                sandbox_permissions: SandboxPermissions::UseDefault,
                additional_permissions: None,
                justification: None,
                tty: false,
                proposed_execpolicy_amendment: None,
            })
        }
    }

    impl Sandboxable for DeniedOnceRuntime {
        fn sandbox_preference(&self) -> codex_sandboxing::SandboxablePreference {
            codex_sandboxing::SandboxablePreference::Auto
        }
    }

    impl ToolRuntime<TurnEnvironment, String> for DeniedOnceRuntime {
        fn turn_environment<'a>(&self, request: &'a TurnEnvironment) -> &'a TurnEnvironment {
            request
        }

        async fn run(
            &mut self,
            _request: &TurnEnvironment,
            _attempt: &SandboxAttempt<'_>,
            _context: &ToolCtx,
        ) -> Result<String, ToolError> {
            self.attempts += 1;
            if self.attempts == 1 {
                return Err(ToolError::Codex(CodexErr::Sandbox(SandboxErr::Denied {
                    output: Box::new(ExecToolCallOutput {
                        exit_code: 1,
                        ..Default::default()
                    }),
                    network_policy_decision: Some(NetworkPolicyDecisionPayload {
                        decision: NetworkPolicyDecision::Ask,
                        source: NetworkDecisionSource::Decider,
                        protocol: Some(NetworkApprovalProtocol::Https),
                        host: Some("example.com".to_string()),
                        port: Some(443),
                        reason: None,
                    }),
                })));
            }
            Ok("sandbox-retry-succeeded".to_string())
        }
    }

    let (session, mut action_turn, events) = make_session_and_context_with_rx().await;
    let step_context = captured_step_with_user_reviewer(
        &mut action_turn,
        AskForApproval::OnRequest,
        AskForApproval::UnlessTrusted,
    );

    let current_turn = activate_turn_with_new_review_authority(&session).await;
    assert_ne!(action_turn.sub_id, current_turn.sub_id);

    let call_id = "captured-action-sandbox-retry";
    let context = ToolCtx {
        session: Arc::clone(&session),
        step_context,
        cancellation_token: CancellationToken::new(),
        call_id: call_id.to_string(),
        tool_name: codex_tools::ToolName::plain("exec_command"),
    };
    let mut environment = context
        .step_context
        .environments
        .resolve_env(/*target*/ None)
        .expect("default environment")
        .clone();
    environment.config_mut().network_policy = Some(environment_policy_from_config(
        &NetworkProxyConfig {
            enabled: true,
            ..Default::default()
        },
        /*managed_allowed_domains_only*/ false,
    ));
    let mut orchestrator = ToolOrchestrator::new();
    let mut runtime = DeniedOnceRuntime::default();
    let approve = async {
        let approval = next_exec_approval(&events).await;
        assert_eq!(approval.call_id, call_id);
        assert_eq!(approval.turn_id, action_turn.sub_id);
        assert_eq!(
            approval.network_approval_context,
            Some(NetworkApprovalContext {
                host: "example.com".to_string(),
                protocol: NetworkApprovalProtocol::Https,
            })
        );
        session
            .resolve_exec_approval(
                approval.effective_approval_id(),
                Some(current_turn.sub_id.clone()),
                ReviewDecision::Abort,
                /*submissions*/ None,
            )
            .await;
        session
            .resolve_exec_approval(
                approval.effective_approval_id(),
                Some(approval.turn_id),
                ReviewDecision::Approved,
                /*submissions*/ None,
            )
            .await;
    };

    let (output, ()) = tokio::join!(
        orchestrator.run(&mut runtime, &environment, &context),
        approve
    );
    assert_eq!(
        output
            .expect("approved sandbox retry should succeed")
            .output,
        "sandbox-retry-succeeded"
    );
    assert_eq!(runtime.attempts, 2);
}

#[tokio::test]
async fn guardian_allows_unified_exec_additional_permissions_requests_past_policy_validation() {
    let (mut session, mut turn_context_raw) = make_session_and_context().await;
    Arc::make_mut(&mut turn_context_raw.config)
        .permissions
        .approval_policy
        .set(AskForApproval::OnRequest)
        .expect("test setup should allow updating approval policy");
    Arc::make_mut(&mut turn_context_raw.config)
        .features
        .enable(Feature::GuardianApproval)
        .expect("test setup should allow enabling guardian approvals");
    session
        .features
        .enable(Feature::ExecPermissionApprovals)
        .expect("test setup should allow enabling request permissions");
    let session = Arc::new(session);
    let turn_context = Arc::new(turn_context_raw);
    let tracker = Arc::new(tokio::sync::Mutex::new(TurnDiffTracker::new()));
    let step_context = StepContext::for_test(Arc::clone(&turn_context));

    let handler = ExecCommandHandler::default();
    let resp = handler
        .handle(ToolInvocation {
            session: Arc::clone(&session),
            turn: Arc::clone(&turn_context),
            step_context,
            cancellation_token: CancellationToken::new(),
            tracker: Arc::clone(&tracker),
            call_id: "exec-call".into(),
            tool_name: codex_tools::ToolName::plain("exec_command"),
            source: crate::tools::context::ToolCallSource::Direct,
            native_call: None,
            environments: Default::default(),
            payload: ToolPayload::Function {
                arguments: serde_json::json!({
                    "cmd": "echo hi",
                    "sandbox_permissions": SandboxPermissions::WithAdditionalPermissions,
                    "justification": "need additional sandbox permissions",
                })
                .to_string(),
            },
        })
        .await;

    let Err(FunctionCallError::RespondToModel(output)) = resp else {
        panic!("expected validation error result");
    };

    assert_eq!(
        output,
        "missing `additional_permissions`; provide at least one of `network` or `file_system` when using `with_additional_permissions`"
    );
}

#[tokio::test]
async fn compaction_initial_context_preserves_separate_guardian_developer_message() {
    let (session, mut turn_context) = make_session_and_context().await;
    update_turn_settings_for_test(&mut turn_context, |settings| {
        update_selected_settings_for_test(settings, |selected| {
            selected.collaboration_mode.settings.reasoning_effort =
                Some(ReasoningEffortConfig::Persistent);
        });
    });
    let guardian_policy = "guardian policy".to_string();
    let guardian_source =
        SessionSource::SubAgent(SubAgentSource::Other(GUARDIAN_REVIEWER_NAME.to_string()));

    {
        let mut state = session.state.lock().await;
        state.session_configuration.session_source = guardian_source.clone();
    }
    turn_context.session_source = guardian_source;
    turn_context.developer_instructions = Some(guardian_policy.clone());
    let turn_context = Arc::new(turn_context);
    let step_context = StepContext::for_test(Arc::clone(&turn_context));
    let world_state = Arc::new(
        session
            .build_world_state_for_step(&step_context, /*new_window*/ true)
            .await
            .expect("world state should build"),
    );
    let (refreshed, _) = crate::compact::build_compaction_replacement_history(
        &session,
        &step_context,
        &world_state,
        Vec::new(),
    )
    .await;

    let developer_messages = refreshed
        .iter()
        .map(|item| &item.item)
        .filter_map(|item| match item {
            ResponseItem::Message { role, content, .. } if role == "developer" => {
                crate::content_items_to_text(content).map(|text| {
                    (
                        text,
                        item.executed_tool_call_metadata()
                            .and_then(|metadata| metadata.content_item_kinds.clone()),
                    )
                })
            }
            _ => None,
        })
        .collect::<Vec<_>>();

    assert!(
        !developer_messages
            .iter()
            .any(|(message, _)| message.contains("<persistent_mode>")),
        "guardian context must not inherit persistent-mode proactivity"
    );
    assert!(developer_messages.len() >= 2);
    assert_eq!(
        developer_messages.last(),
        Some(&(
            guardian_policy,
            Some(vec![ContentItemKind("guardian.policy".to_string())]),
        ))
    );
}

#[tokio::test]
#[cfg(unix)]
async fn exec_command_allows_sticky_turn_permissions_without_inline_request_permissions_feature() {
    let (mut session, turn_context_raw) = make_session_and_context().await;
    session
        .features
        .enable(Feature::RequestPermissionsTool)
        .expect("test setup should allow enabling request permissions tool");
    turn_context_raw.record_granted_permissions(
        codex_exec_server::LOCAL_ENVIRONMENT_ID,
        PermissionProfile {
            network: Some(NetworkPermissions {
                enabled: Some(true),
            }),
            ..Default::default()
        },
        /*strict_auto_review*/ false,
    );
    let session = Arc::new(session);
    let turn_context = Arc::new(turn_context_raw);

    let handler = crate::tools::handlers::ExecCommandHandler::default();
    #[allow(deprecated)]
    let workdir = Some(turn_context.cwd.to_string_lossy().to_string());
    let step_context = StepContext::for_test(Arc::clone(&turn_context));
    let resp = handler
        .handle(ToolInvocation {
            session: Arc::clone(&session),
            turn: Arc::clone(&turn_context),
            step_context,
            cancellation_token: CancellationToken::new(),
            tracker: Arc::new(tokio::sync::Mutex::new(TurnDiffTracker::new())),
            call_id: "sticky-turn-grant".into(),
            tool_name: codex_tools::ToolName::plain("exec_command"),
            source: crate::tools::context::ToolCallSource::Direct,
            native_call: None,
            environments: Default::default(),
            payload: ToolPayload::Function {
                arguments: serde_json::json!({
                    "cmd": "echo hi",
                    "login": false,
                    "yield_time_ms": 10_000_u64,
                    "workdir": workdir,
                })
                .to_string(),
            },
        })
        .await;

    match resp {
        Ok(output) => {
            let output = expect_text_output(&output);
            assert!(output.contains("hi"));
        }
        Err(FunctionCallError::RespondToModel(output)) => {
            assert!(
                !output.contains("additional permissions are disabled"),
                "sticky turn permissions should bypass inline validation: {output}"
            );
        }
        Err(err) => panic!("unexpected error: {err:?}"),
    }
}

#[tokio::test]
async fn guardian_subagent_does_not_inherit_parent_exec_policy_rules() {
    let codex_home = tempdir().expect("create codex home");
    let project_dir = tempdir().expect("create project dir");
    let rules_dir = project_dir.path().join("rules");
    fs::create_dir_all(&rules_dir).expect("create rules dir");
    fs::write(
        rules_dir.join("deny.rules"),
        r#"prefix_rule(pattern=["rm"], decision="forbidden")"#,
    )
    .expect("write policy file");

    let mut config = build_test_config(codex_home.path()).await;
    config.cwd = project_dir.abs();
    config.config_layer_stack = ConfigLayerStack::new(
        vec![ConfigLayerEntry::new(
            ConfigLayerSource::Project {
                dot_codex_folder: project_dir.path().abs(),
            },
            toml::Value::Table(Default::default()),
        )],
        ConfigRequirements::default(),
        ConfigRequirementsToml::default(),
    )
    .expect("config layer stack");

    let command = [vec!["rm".to_string()]];
    let parent_exec_policy = ExecPolicyManager::load(&config.config_layer_stack)
        .await
        .expect("load parent exec policy");
    assert_eq!(
        parent_exec_policy
            .current()
            .check_multiple(command.iter(), &|_| Decision::Allow),
        Evaluation {
            decision: Decision::Forbidden,
            matched_rules: vec![RuleMatch::PrefixRuleMatch {
                matched_prefix: vec!["rm".to_string()],
                decision: Decision::Forbidden,
                resolved_program: None,
                justification: None,
            }],
        }
    );

    let auth_manager = AuthManager::from_auth_for_testing(CodexAuth::from_api_key("Test API Key"));
    let models_manager = models_manager_with_provider(
        config.codex_home.to_path_buf(),
        auth_manager.clone(),
        config.model_provider.clone(),
    );
    let plugins_manager = Arc::new(plugins_manager_for_config(
        &config,
        Arc::clone(&auth_manager),
    ));
    let skills_service = Arc::new(HostSkillsService::new(
        config.codex_home.clone(),
        /*bundled_skills_enabled*/ true,
    ));
    let mcp_manager = Arc::new(McpManager::new(Arc::clone(&plugins_manager)));
    let thread_store = Arc::new(codex_thread_store::LocalThreadStore::new(
        codex_thread_store::LocalThreadStoreConfig::from_config(&config),
        /*state_db*/ None,
    ));

    let mut thread_extension_init = codex_extension_api::ExtensionDataInit::default();
    thread_extension_init.insert(codex_extension_api::SessionIsolation::Isolated);
    let (session, io) = Session::spawn(SessionSpawnArgs {
        child_service_tier: None,
        attached_thread: false,
        startup: None,
        config,
        request_country: Default::default(),
        prompt_cache_key: PromptCacheKey::default(),
        allow_provider_model_fallback: false,
        instructions: Default::default(),
        installation_id: "11111111-1111-4111-8111-111111111111".to_string(),
        auth_manager,
        runtime_auth: Default::default(),
        models_manager,
        git_root_discovery: Arc::default(),
        environment_manager: Arc::new(EnvironmentManager::default_for_tests()),
        skills_service,
        plugins_manager,
        mcp_manager,
        network_proxy_hosting: crate::NetworkProxyHosting::default(),
        code_mode_session_provider: Arc::new(codex_code_mode::DisabledCodeModeSessionProvider),
        extensions: codex_extension_api::empty_extension_registry(),
        conversation_history: InitialHistory::New,
        create_preparation: None,
        resume_preparation: None,
        history_initialization: HistoryInitialization::New,
        disabled_plugin_ids: None,
        requested_history_mode: None,
        fork_persistence: ForkPersistence::Copied,
        session_source: SessionSource::SubAgent(SubAgentSource::Other(
            GUARDIAN_REVIEWER_NAME.to_string(),
        )),
        forked_from_thread_id: None,
        parent_thread_id: None,
        thread_source: None,
        originator: "test_originator".to_string(),
        agent_control: LocalAgentControl::default().into(),
        dynamic_tools: Vec::new(),
        metrics_service_name: None,
        inherited_environments: None,
        inherited_model_id_mapping: None,
        inherited_exec_policy: Some(Arc::new(parent_exec_policy)),
        parent_rollout_thread_trace: codex_rollout_trace::ThreadTraceContext::disabled(),
        user_shell_override: None,
        parent_trace: None,
        environment_requests: Vec::new(),
        thread_extension_init,
        turn_extension_init: Default::default(),
        client_mcp_extensions: ClientMcpExtensions::default(),
        reserved_thread_id: None,
        analytics_events_client: None,
        image_store: crate::thread_manager::passthrough_image_store(),
        thread_store,
        attestation_provider: None,
        external_time_provider: None,
        inherited_multi_agent_version: None,
        git_enrichment_policy: GitEnrichmentPolicy::Skip,
        windows_sandbox_proxy_settings_mode:
            codex_sandboxing::WindowsSandboxProxySettingsMode::Preserve,
    })
    .await
    .expect("spawn guardian subagent");

    assert_eq!(
        session
            .services
            .exec_policy
            .current()
            .check_multiple(command.iter(), &|_| Decision::Allow),
        Evaluation {
            decision: Decision::Allow,
            matched_rules: vec![RuleMatch::HeuristicsRuleMatch {
                command: vec!["rm".to_string()],
                decision: Decision::Allow,
            }],
        }
    );
    drop(io);
}

#[tokio::test]
async fn failed_private_guardian_review_flushes_without_requesting_a_checkpoint() {
    let (mut session, turn, events) = make_session_and_context_with_rx().await;
    let reviewer = Arc::get_mut(&mut session).expect("unshared session");
    reviewer
        .state
        .get_mut()
        .session_configuration
        .trusted_guardian_reviewer = true;
    let store = attach_in_memory_thread_store(reviewer).await;
    *turn.terminal_error.lock().await = Some(codex_protocol::protocol::ErrorEvent {
        message: "review failed".into(),
        codex_error_info: Some(CodexErrorInfo::InternalServerError),
        misalignment: None,
    });

    session.spawn_task(turn, Vec::new(), CompletingTask).await;
    let event = recv_terminal_event(&events, TerminalEventKind::TurnComplete).await;
    assert!(matches!(
        event.msg,
        EventMsg::TurnComplete(TurnCompleteEvent { error: Some(_), .. })
    ));
    let calls = store.calls().await;
    assert_eq!((calls.flush_thread, calls.persist_thread), (1, 0));
}

#[tokio::test]
async fn guardian_completion_flushes_deferred_nfs_metadata_before_shutdown() -> anyhow::Result<()> {
    let (mut session, turn, events) = make_session_and_context_with_rx().await;
    let reviewer = Arc::get_mut(&mut session).expect("unshared session");
    let config = &mut reviewer.state.get_mut().session_configuration;
    config.trusted_guardian_reviewer = true;
    config.history_mode = ThreadHistoryMode::Paginated;

    let home = tempdir()?;
    let store = codex_thread_store::LocalThreadStoreConfig {
        codex_home: home.path().to_path_buf(),
        sqlite: codex_state::SqliteConfig::new_for_testing_on_nfs(home.path().abs()),
        default_model_provider_id: turn.config.model_provider_id.clone(),
    };
    let db = codex_state::StateRuntime::init(
        store.sqlite.clone(),
        store.default_model_provider_id.clone(),
    )
    .await?;
    reviewer.services.thread_store = Arc::new(LocalThreadStore::new(store, Some(db.clone())));
    attach_thread_persistence(reviewer).await;

    let mut context = turn.to_turn_context_item();
    context.model = "review-model".to_string();
    let thread = session.live_thread().expect("reviewer persistence");
    thread
        .append_items(&[RolloutItem::TurnContext(context)])
        .await?;
    // Read SQLite directly before another flush or shutdown can apply the pending update.
    let read_model = async || {
        db.get_thread(session.thread_id)
            .await
            .expect("read SQLite")
            .expect("reviewer row")
            .model
    };
    assert_eq!(read_model().await, None);

    session.spawn_task(turn, Vec::new(), CompletingTask).await;
    let event = recv_terminal_event(&events, TerminalEventKind::TurnComplete).await;
    assert!(matches!(
        event.msg,
        EventMsg::TurnComplete(TurnCompleteEvent { error: None, .. })
    ));
    assert_eq!(read_model().await.as_deref(), Some("review-model"));
    thread.shutdown().await?;
    db.close().await;
    Ok(())
}
