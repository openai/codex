use super::*;
use crate::agents_md_manager::AgentsMdManager;
use crate::context::ContextualUserFragment;
use crate::context_manager::ContextManager;
use crate::guardian_review::ReviewRetrieval;
use crate::session::Submission;
use crate::session::submission::SubmissionOp;
use codex_guardian_reviewer::GuardianReviewResponse;
use codex_guardian_reviewer::ReviewerRequest;
use codex_guardian_reviewer::guardian_output_contract_prompt;
use codex_history::CodexHarnessMetadata;
use codex_history::ResponseItemEnvelope;
use codex_models_manager::model_info::model_info_from_slug;
use codex_prompts::GuardianPolicyInstructions;
use codex_prompts::ResolvedModelMessages;
use codex_protocol::TranscriptFormat;
use codex_protocol::openai_models::AutoReviewMessages;
use codex_protocol::openai_models::ModelMessages;
use codex_protocol::protocol::AgentStatus;
use codex_protocol::protocol::ErrorEvent;
use codex_protocol::protocol::TurnAbortReason;
use codex_protocol::protocol::TurnAbortedEvent;
use codex_protocol::protocol::TurnCompleteEvent;
use codex_protocol_test_support::ContentItemTestExt;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn shared_review_requires_the_same_workspace_even_when_the_reuse_key_matches() {
    let (mut reviewer, _, _) = test_review_session().await;
    for changed_cwd in [false, true] {
        let mut params = test_review_params().await;
        reviewer.session = Arc::clone(&params.parent_session);
        if changed_cwd {
            let env = params.parent_context.environments.ready_mut(/*index*/ 0);
            env.selection.cwd = env.selection.cwd.join("other").unwrap();
        }
        let setup = setup::prepare_review(params).await.unwrap().setup();
        reviewer.reuse_key = setup.reuse_key(/*previous*/ None);
        assert_eq!(setup.can_share_session(&reviewer).await, !changed_cwd);
    }
}

#[tokio::test]
async fn run_review_preserves_evidence_during_parent_compaction() {
    const EVIDENCE: &str = "The inspected repository is public.";
    let (parent, turn, _events) =
        crate::session::tests::make_session_and_context_with_auth_and_config_and_rx(
            codex_login::CodexAuth::from_api_key("Test API Key"),
            Vec::new(),
            |config| {
                config.features.disable(Feature::TokenBudget).unwrap();
            },
        )
        .await;
    let mut params = test_review_params().await;
    params.spawn_config = build_guardian_review_session_config(
        crate::guardian::test_host::build_reviewer_config(turn.config.as_ref())
            .expect("reviewer config"),
        /*live_network_config*/ None,
        &params.review_model.model,
        params.review_model.reasoning_effort.clone(),
        params.parent_context.reasoning_summary,
        params.parent_context.personality,
        ResolvedModelMessages::bundled(),
        /*deny_threshold_basis_points*/ None,
        ReviewRetrieval::ConversationHistory,
        /*managed_reviewer*/ None,
    )
    .unwrap();
    params.parent_session = Arc::clone(&parent);
    let parent_uri = "wss://review-snapshot.chatgpt.com/backend-api/codex/responses"
        .parse()
        .unwrap();
    let mut headers = http::HeaderMap::new();
    headers.insert(
        http::header::SET_COOKIE,
        http::HeaderValue::from_static("__oailb=original-parent; Path=/; Secure; Max-Age=3600"),
    );
    turn.extension_data.insert(super::super::ParentResponse {
        id: "original-response".to_owned(),
        routing_affinity: codex_http_client::ChatGptRoutingAffinity::from_response(
            &parent_uri,
            &headers,
        ),
    });
    params.parent_context = GuardianReviewContext::from(Arc::clone(&turn));
    let evidence: ResponseItem = serde_json::from_value(serde_json::json!({
        "type": "function_call_output", "call_id": "prior-inspection", "output": EVIDENCE
    }))
    .unwrap();
    parent
        .record_conversation_items(&turn, turn.model_info(), &[evidence])
        .await;
    params.parent_history = parent.clone_history().await;

    // An idle, prewarmed reviewer is a normal manager state.
    let (mut reviewer, tx_event, rx_sub) = test_review_session().await;
    reviewer.reuse_key = GuardianReviewSessionReuseKey::from_spawn_config(
        &params.spawn_config,
        parent.inherited_instructions().await,
        params.parent_history.history_version(),
        GuardianContextMode::ThreadOwned,
    )
    .with_environments(params.parent_context.environments())
    .with_node_repl_policy_eligibility(
        params
            .parent_context
            .turn()
            .model_info()
            .node_repl_auto_review_required,
    )
    .with_node_repl_policy(&params.node_repl_policy);
    let reviewer_session = Arc::clone(&reviewer.session);
    let manager = prewarm_test_session(&params, reviewer).await;
    // Capture the review context, then compact the parent before the reviewer builds its prompt.
    let prepared = setup::prepare_review(params).await.unwrap();
    turn.extension_data.insert(super::super::ParentResponse {
        id: "later-response".to_owned(),
        routing_affinity: None,
    });
    let checkpoint: ResponseItem = serde_json::from_value(serde_json::json!({
        "type": "compaction", "id": "cmp_new", "encrypted_content": "new-checkpoint"
    }))
    .unwrap();
    let (window_number, window_ids) = parent.advance_auto_compact_window().await;
    parent
        .replace_compacted_history(
            vec![checkpoint.into()],
            turn.to_turn_context_item(),
            crate::context::world_state::WorldStateSnapshot::default(),
            /*rejected_audio_file_ids*/ Default::default(),
            crate::compact::CompactedHistoryMetadata {
                input_goal_ids: Default::default(),
                message: String::new(),
                window_number,
                window_ids,
                compaction_response_id: None,
                compaction_model_hash: Some("matching".to_owned()),
                reviewer_compaction_hash: Some("matching".to_owned()),
            },
        )
        .await;
    let ((outcome, _), submitted_text) = tokio::join!(manager.review(prepared), async {
        let submission = rx_sub.recv().await.unwrap();
        let pending = reviewer_session
            .services
            .thread_extension_data
            .get::<super::super::PendingReviewRouting>()
            .unwrap();
        let parent = pending.0.as_ref().unwrap();
        assert_eq!(parent.id, "original-response");
        assert_eq!(
            parent
                .routing_affinity
                .as_ref()
                .unwrap()
                .cookie_header(&parent_uri),
            Some(http::HeaderValue::from_static("__oailb=original-parent"))
        );
        let id = submission.id;
        let SubmissionOp::TurnInput { request, reply, .. } = submission.op else {
            panic!("expected reviewer prompt");
        };
        let codex_protocol::turn_input::TurnInput::UserInput { content, .. } = request.input else {
            panic!("expected user input");
        };
        let text = serde_json::to_string(&content).unwrap();
        reply
            .send(Ok(TurnInputSubmission::Started {
                user_item_uuid: None,
                root_turn_id: id.clone(),
                turn_id: id.clone(),
            }))
            .unwrap();
        tx_event
            .send(turn_complete_event(
                &id,
                Some("review finished"),
                /*time_to_first_token_ms*/ None,
            ))
            .await
            .unwrap();
        text
    });
    assert!(
        reviewer_session
            .services
            .thread_extension_data
            .get::<super::super::PendingReviewRouting>()
            .is_none()
    );
    assert!(!submitted_text.contains("__oailb"));
    assert!(matches!(
        outcome,
        GuardianReviewSessionOutcome::Completed(Ok(_))
    ));
    assert!(
        submitted_text.contains(EVIDENCE),
        "review must retain evidence from before the concurrent compaction: {submitted_text}"
    );
}

async fn test_review_session() -> (
    GuardianReviewSession,
    async_channel::Sender<Event>,
    async_channel::Receiver<Box<Submission>>,
) {
    let (session, _turn, _rx) = crate::session::tests::make_session_and_context_with_rx().await;
    let (tx_sub, rx_sub) = async_channel::bounded(4);
    let (tx_event, rx_event) = async_channel::unbounded();
    let (_agent_status_tx, agent_status) = tokio::sync::watch::channel(AgentStatus::PendingInit);
    let reuse_key = GuardianReviewSessionReuseKey::from_spawn_config(
        session.get_config().await.as_ref(),
        session.inherited_instructions().await,
        session.clone_history().await.history_version(),
        GuardianContextMode::Legacy,
    );

    (
        GuardianReviewSession {
            session,
            io: SessionIo {
                tx_sub,
                rx_event,
                agent_status,
                session_loop_termination: crate::session::completed_session_loop_termination(),
            },
            cancel_token: CancellationToken::new(),
            reuse_key,
            state: Arc::new(Mutex::new(GuardianReviewState {
                conversation: ConversationState::default(),
                fresh_parent_checkpoint: false,
                transcript_history_version: 0,
                transcript_source: None,
                last_admitted_node_repl_response_sequence: 0,
                pending_node_repl_evidence_admission: None,
            })),
        },
        tx_event,
        rx_sub,
    )
}

fn turn_complete_event(
    turn_id: &str,
    last_agent_message: Option<&str>,
    time_to_first_token_ms: Option<i64>,
) -> Event {
    Event {
        id: turn_id.to_string(),
        msg: EventMsg::TurnComplete(TurnCompleteEvent {
            root_turn_id: None,
            turn_id: turn_id.to_string(),
            client_turn_id: None,
            started_at: None,
            last_agent_message: last_agent_message.map(str::to_string),
            error: None,
            completed_at: None,
            duration_ms: None,
            time_to_first_token_ms,
        }),
    }
}

fn turn_aborted_event(turn_id: &str) -> Event {
    Event {
        id: turn_id.to_string(),
        msg: EventMsg::TurnAborted(TurnAbortedEvent {
            root_turn_id: None,
            turn_id: Some(turn_id.to_string()),
            client_turn_id: None,
            started_at: None,
            reason: TurnAbortReason::Interrupted,
            error: None,
            completed_at: None,
            duration_ms: None,
        }),
    }
}

async fn test_review_params() -> GuardianReviewSessionParams {
    let (session, turn) = crate::session::tests::make_session_and_context().await;
    let model = turn.model_info().slug.clone();
    let reasoning_effort = turn.reasoning_effort().cloned();
    let reasoning_summary = turn.reasoning_summary();
    let personality = turn.personality();
    #[allow(deprecated)]
    let cwd = turn.cwd.clone();
    let spawn_config = build_guardian_review_session_config(
        crate::guardian::test_host::build_reviewer_config(turn.config.as_ref())
            .expect("reviewer config"),
        /*live_network_config*/ None,
        model.as_str(),
        reasoning_effort.clone(),
        reasoning_summary,
        personality,
        ResolvedModelMessages::bundled(),
        /*deny_threshold_basis_points*/ None,
        ReviewRetrieval::ConversationHistory,
        /*managed_reviewer*/ None,
    )
    .expect("guardian config");

    GuardianReviewSessionParams {
        authorization: None,
        parent_history: session.clone_history().await,
        parent_session: Arc::new(session),
        parent_context: GuardianReviewContext::from(Arc::new(turn)),
        spawn_config,
        reviewer_header_model: None,
        node_repl_policy: GuardianNodeReplPolicy::from_messages(ResolvedModelMessages::bundled()),
        category: GuardianScope::Shell,
        request: GuardianApprovalRequest::ExecCommand {
            id: "shell-1".to_string(),
            environment_id: codex_exec_server::LOCAL_ENVIRONMENT_ID.to_string(),
            command: vec!["git".to_string(), "status".to_string()],
            cwd: cwd.clone().into(),
            guardian_cwd: codex_utils_path_uri::LegacyAppPathString::from_abs_path(&cwd),
            sandbox_permissions: crate::sandboxing::SandboxPermissions::UseDefault,
            additional_permissions: None,
            justification: Some("Inspect repo state.".to_string()),
            tty: false,
        },
        reasons: ApprovalRequestReasons::default(),
        deny_threshold_basis_points: None,
        review_model: ReviewModel {
            model,
            reasoning_effort,
            default_review_model_id: "codex-auto-review".to_string(),
            catalog_contains_auto_review: true,
            model_overridden: false,
            model_override: None,
        },
        external_cancel: None,
        deadline: codex_guardian_reviewer::ReviewDeadline::At(
            tokio::time::Instant::now() + Duration::from_secs(30),
        ),
    }
}

#[test_case::test_case(ReviewRetrieval::ConversationHistory; "conversation history")]
#[test_case::test_case(ReviewRetrieval::Extension("board".into()); "dedicated turn")]
#[test_case::test_case(ReviewRetrieval::PersistentShadow("board".into()); "persistent shadow")]
#[tokio::test]
async fn guardian_inherits_temporary_websocket_fallback(retrieval: ReviewRetrieval) {
    const EXPECTED_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

    let (parent, turn) = crate::session::tests::make_session_and_context().await;
    let client = &parent.services.model_client;
    assert!(client.new_session().try_switch_fallback_transport(
        &turn.session_telemetry,
        &codex_protocol::error::CodexErr::Timeout,
    ));
    let manager = parent
        .guardian_review_session()
        .expect("Guardian pool installed");
    let prepared = setup::prepare_prewarm(Arc::new(parent), Arc::new(turn), retrieval)
        .await
        .expect("prepare prewarm");
    let key = prepared.reuse_key(/*previous*/ None);
    manager
        .prewarm(Arc::new(prepared), key)
        .await
        .expect("spawn reviewer during fallback");
    let review = manager.trunk().await.expect("prewarmed reviewer");
    assert_eq!(
        review.session.provider().await.websocket_connect_timeout(),
        EXPECTED_CONNECT_TIMEOUT
    );
    let client = &review.session.services.model_client;
    client.retry_websocket_at_request_start();
    assert!(!client.responses_websocket_enabled());
    tokio::time::pause();
    tokio::time::advance(Duration::from_mins(5)).await;
    tokio::time::resume();
    client.retry_websocket_at_request_start();
    assert!(client.responses_websocket_enabled());
    manager.shutdown().await;
}

#[tokio::test]
async fn spawned_guardian_reuse_key_matches_inherited_instructions() {
    struct SharedProvider;
    impl codex_extension_api::ThreadInstructionsProvider for SharedProvider {
        fn share_with_subagents(&self) -> bool {
            true
        }

        fn load_thread_instructions(&self) -> codex_extension_api::LoadInstructionsFuture<'_> {
            panic!("isolated reviewers must not load the parent's provider")
        }
    }

    let mut params = test_review_params().await;
    let latest = Some(Instructions {
        text: "latest thread instructions".to_string(),
        source: None,
    });
    let latest_global = Some(Instructions {
        text: "latest global instructions".to_string(),
        source: None,
    });
    let parent = Arc::get_mut(&mut params.parent_session).expect("unshared parent session");
    parent.services.agents_md_manager = Arc::new(AgentsMdManager::new(SessionInstructions {
        user: latest_global.clone(),
        thread: latest.clone(),
        thread_provider: Some(Arc::new(SharedProvider)),
        ..Default::default()
    }));
    // Reproduce an update between reuse-key capture and reviewer creation.
    let stale_key = GuardianReviewSessionReuseKey::from_spawn_config(
        &params.spawn_config,
        SessionInstructions {
            thread: Some(Instructions {
                text: "previous thread instructions".to_string(),
                source: None,
            }),
            ..Default::default()
        },
        /*parent_history_version*/ 0,
        GuardianContextMode::ThreadOwned,
    );
    let expected_key = GuardianReviewSessionReuseKey {
        user_instructions: latest_global,
        thread_instructions: latest.clone(),
        ..stale_key.clone()
    };
    let manager = params
        .parent_session
        .guardian_review_session()
        .expect("Guardian pool installed");
    let prepared = setup::prepare_review(params).await.expect("prepare review");
    manager
        .prewarm(prepared.setup(), stale_key)
        .await
        .expect("spawn reviewer after instruction update");
    let review = manager.trunk().await.expect("prewarmed reviewer");

    assert_eq!(review.reuse_key, expected_key);
    let inherited = review.session.inherited_instructions().await;
    assert_eq!(inherited.thread, latest);
    assert!(inherited.thread_provider.is_none());
    manager.shutdown().await;
}

#[tokio::test]
async fn guardian_review_session_config_change_invalidates_cached_session() {
    let parent_config = crate::config::test_config().await;
    let cached_spawn_config = build_guardian_review_session_config(
        crate::guardian::test_host::build_reviewer_config(&parent_config).expect("reviewer config"),
        /*live_network_config*/ None,
        "active-model",
        /*reasoning_effort*/ None,
        ReasoningSummaryConfig::default(),
        /*personality*/ None,
        ResolvedModelMessages::bundled(),
        /*deny_threshold_basis_points*/ None,
        ReviewRetrieval::ConversationHistory,
        /*managed_reviewer*/ None,
    )
    .expect("cached guardian config");
    let cached_reuse_key = GuardianReviewSessionReuseKey::from_spawn_config(
        &cached_spawn_config,
        SessionInstructions::default(),
        /*parent_history_version*/ 0,
        GuardianContextMode::Legacy,
    );

    let mut changed_parent_config = parent_config;
    changed_parent_config.model_provider.base_url =
        Some("https://guardian.example.invalid/v1".to_string());
    let next_spawn_config = build_guardian_review_session_config(
        crate::guardian::test_host::build_reviewer_config(&changed_parent_config)
            .expect("reviewer config"),
        /*live_network_config*/ None,
        "active-model",
        /*reasoning_effort*/ None,
        ReasoningSummaryConfig::default(),
        /*personality*/ None,
        ResolvedModelMessages::bundled(),
        /*deny_threshold_basis_points*/ None,
        ReviewRetrieval::ConversationHistory,
        /*managed_reviewer*/ None,
    )
    .expect("next guardian config");
    let next_reuse_key = GuardianReviewSessionReuseKey::from_spawn_config(
        &next_spawn_config,
        SessionInstructions::default(),
        /*parent_history_version*/ 0,
        GuardianContextMode::Legacy,
    );

    assert_eq!(
        cached_reuse_key.cwd,
        PathUri::from_abs_path(&cached_spawn_config.cwd)
    );
    assert_ne!(cached_reuse_key, next_reuse_key);
    assert_eq!(
        cached_reuse_key,
        GuardianReviewSessionReuseKey::from_spawn_config(
            &cached_spawn_config,
            SessionInstructions::default(),
            /*parent_history_version*/ 0,
            GuardianContextMode::Legacy,
        )
    );

    assert_ne!(
        cached_reuse_key,
        GuardianReviewSessionReuseKey::from_spawn_config(
            &cached_spawn_config,
            SessionInstructions::default(),
            /*parent_history_version*/ 1,
            GuardianContextMode::Legacy,
        )
    );
    assert_ne!(
        cached_reuse_key.clone(),
        GuardianReviewSessionReuseKey {
            thread_instructions: Some(Instructions {
                text: "updated thread instructions".to_string(),
                source: None,
            }),
            ..cached_reuse_key.clone()
        },
        "changing thread instructions must invalidate reviewer history"
    );
    assert_ne!(
        cached_reuse_key
            .clone()
            .with_node_repl_policy_eligibility(/*required*/ false),
        cached_reuse_key
            .clone()
            .with_node_repl_policy_eligibility(/*required*/ true),
        "switching parent-model Node REPL eligibility must invalidate reviewer history"
    );
    let mut model = model_info_from_slug("active-model");
    model.model_messages = Some(
        serde_json::from_value(serde_json::json!({
            "auto_review": { "node_repl_policy": "Catalog REPL policy." }
        }))
        .expect("catalog model messages"),
    );
    assert_ne!(
        cached_reuse_key
            .clone()
            .with_node_repl_policy(&GuardianNodeReplPolicy::from_messages(
                ResolvedModelMessages::bundled()
            ),),
        cached_reuse_key.with_node_repl_policy(&GuardianNodeReplPolicy::from_messages(
            ResolvedModelMessages::from_model(&model)
        ),),
        "changing the effective Node REPL policy must invalidate reviewer history"
    );

    let mut compaction_disabled_config = cached_spawn_config;
    compaction_disabled_config
        .features
        .disable(Feature::GuardianReuseParentCompaction)
        .expect("Guardian parent-compaction reuse should be configurable");
    assert_eq!(
        GuardianReviewSessionReuseKey::from_spawn_config(
            &compaction_disabled_config,
            SessionInstructions::default(),
            /*parent_history_version*/ 0,
            GuardianContextMode::Legacy,
        ),
        GuardianReviewSessionReuseKey::from_spawn_config(
            &compaction_disabled_config,
            SessionInstructions::default(),
            /*parent_history_version*/ 1,
            GuardianContextMode::Legacy,
        )
    );
}

#[test_case::test_case(GuardianContextMode::ThreadOwned; "thread owned")]
#[test_case::test_case(GuardianContextMode::Legacy; "legacy checkpoint")]
#[tokio::test]
async fn encrypted_parent_compaction_requires_original_item_id(mode: GuardianContextMode) {
    let (session, _) = crate::session::tests::make_session_and_context().await;
    let features = session.get_config().await.features.clone();

    let policy = ReviewContextPolicy::for_context(mode, &features);
    let item = ResponseItem::Compaction {
        id: Some(codex_protocol::ResponseItemId::from_server(
            "cmp_guardian_parent_summary".to_string(),
        )),
        encrypted_content: "encrypted guardian parent summary".to_string(),
        internal_chat_message_metadata_passthrough: None,
    };

    let mut history = ContextManager::default();
    history.replace_annotated(vec![ResponseItemEnvelope {
        item: item.clone(),
        metadata: Some(CodexHarnessMetadata {
            compaction_model_hash: Some("compatible".to_owned()),
            ..Default::default()
        }),
    }]);
    assert_eq!(
        policy
            .parent_compaction(history.annotated_items())
            .expect("valid checkpoint"),
        Some(item)
    );
    // The latest unusable checkpoint must not fall back to the older valid one.
    let mut items = history.annotated_items().to_vec();
    items.push(
        ResponseItem::Compaction {
            id: None,
            encrypted_content: "encrypted guardian parent summary".to_string(),
            internal_chat_message_metadata_passthrough: None,
        }
        .into(),
    );
    history.replace_annotated(items);
    let result = policy.parent_compaction(history.annotated_items());
    if mode == GuardianContextMode::ThreadOwned {
        assert!(result.is_err());
    } else {
        assert_eq!(result.expect("legacy omission"), None);
    }
}

#[tokio::test]
async fn guardian_review_session_compact_scope_change_invalidates_cached_session() {
    let parent_config = crate::config::test_config().await;
    let cached_spawn_config = build_guardian_review_session_config(
        crate::guardian::test_host::build_reviewer_config(&parent_config).expect("reviewer config"),
        /*live_network_config*/ None,
        "active-model",
        /*reasoning_effort*/ None,
        ReasoningSummaryConfig::default(),
        /*personality*/ None,
        ResolvedModelMessages::bundled(),
        /*deny_threshold_basis_points*/ None,
        ReviewRetrieval::ConversationHistory,
        /*managed_reviewer*/ None,
    )
    .expect("cached guardian config");
    let cached_reuse_key = GuardianReviewSessionReuseKey::from_spawn_config(
        &cached_spawn_config,
        SessionInstructions::default(),
        /*parent_history_version*/ 0,
        GuardianContextMode::Legacy,
    );

    let mut changed_parent_config = parent_config;
    changed_parent_config.model_auto_compact_token_limit_scope =
        AutoCompactTokenLimitScope::BodyAfterPrefix;
    let next_spawn_config = build_guardian_review_session_config(
        crate::guardian::test_host::build_reviewer_config(&changed_parent_config)
            .expect("reviewer config"),
        /*live_network_config*/ None,
        "active-model",
        /*reasoning_effort*/ None,
        ReasoningSummaryConfig::default(),
        /*personality*/ None,
        ResolvedModelMessages::bundled(),
        /*deny_threshold_basis_points*/ None,
        ReviewRetrieval::ConversationHistory,
        /*managed_reviewer*/ None,
    )
    .expect("next guardian config");
    let next_reuse_key = GuardianReviewSessionReuseKey::from_spawn_config(
        &next_spawn_config,
        SessionInstructions::default(),
        /*parent_history_version*/ 0,
        GuardianContextMode::Legacy,
    );

    assert_ne!(cached_reuse_key, next_reuse_key);
}

#[test_case::test_case(
    Some("Use the managed Guardian policy."),
    Some("Configured Guardian template:\n{{ tenant_policy_config }}"),
    "Use the catalog Guardian policy.",
    Some("Catalog Guardian template:\n{{ tenant_policy_config }}"),
    "Use the managed Guardian policy.",
    "Configured Guardian template:\n{{ tenant_policy_config }}";
    "configured_policy_and_template"
)]
#[test_case::test_case(
    Some("Use the managed Guardian policy."),
    None,
    "Use the catalog Guardian policy.",
    Some("Catalog Guardian template:\n{{ tenant_policy_config }}"),
    "Use the managed Guardian policy.",
    "Catalog Guardian template:\n{{ tenant_policy_config }}";
    "managed_policy_and_catalog_template"
)]
#[test_case::test_case(
    None,
    None,
    "",
    None,
    "",
    ResolvedModelMessages::bundled().auto_review().policy_template;
    "explicit_empty_catalog_policy"
)]
#[test_case::test_case(
    None,
    None,
    "Use the catalog Guardian policy.",
    Some(""),
    "Use the catalog Guardian policy.",
    "";
    "explicit_empty_catalog_template"
)]
#[tokio::test]
async fn guardian_review_session_config_resolves_policy_and_template(
    managed_policy: Option<&str>,
    configured_template: Option<&str>,
    catalog_policy: &str,
    catalog_template: Option<&str>,
    expected_policy: &str,
    expected_template: &str,
) {
    let mut parent_config = crate::config::test_config().await;
    parent_config.guardian_policy_config = managed_policy.map(str::to_owned);
    parent_config.guardian_policy_template = configured_template.map(str::to_owned);
    let mut model = model_info_from_slug("active-model");
    model.model_messages = Some(ModelMessages {
        auto_review: Some(AutoReviewMessages {
            deny_threshold_basis_points: None,
            policy: Some(catalog_policy.into()),
            policy_template: catalog_template.map(Into::into),
            node_repl_policy: None,
            rejection_instructions: None,
            timeout_instructions: None,
        }),
        ..Default::default()
    });

    let guardian_config = build_guardian_review_session_config(
        crate::guardian::test_host::build_reviewer_config(&parent_config).expect("reviewer config"),
        /*live_network_config*/ None,
        "active-model",
        /*reasoning_effort*/ None,
        ReasoningSummaryConfig::default(),
        /*personality*/ None,
        ResolvedModelMessages::from_model(&model),
        /*deny_threshold_basis_points*/ None,
        ReviewRetrieval::ConversationHistory,
        /*managed_reviewer*/ None,
    )
    .expect("guardian config");

    assert_eq!(
        guardian_config.base_instructions,
        Some(
            GuardianPolicyInstructions::new(
                TranscriptFormat::Line,
                expected_policy,
                "",
                expected_template,
                &guardian_output_contract_prompt(/*deny_threshold_basis_points*/ None),
            )
            .render()
            .expect_text()
        )
    );
}

#[tokio::test]
async fn run_review_on_reused_session_waits_for_submitted_turn() {
    let (review_session, tx_event, rx_sub) = test_review_session().await;
    {
        let mut state = review_session.state.lock().await;
        state
            .conversation
            .complete_review(GuardianTranscriptCursor {
                parent_history_version: 0,
                transcript_entry_count: 0,
            });
    }
    let params = test_review_params().await;

    tokio::time::pause();

    let review = tokio::spawn(async move {
        run_review_on_session(
            &review_session,
            &params,
            GuardianReviewSessionKind::TrunkReused,
            codex_guardian_reviewer::ReviewDeadline::At(
                tokio::time::Instant::now() + Duration::from_secs(1),
            ),
        )
        .await
    });
    let submission = rx_sub.recv().await.expect("guardian submission");
    let id = submission.id;
    let SubmissionOp::TurnInput { reply, .. } = submission.op else {
        panic!("expected turn-input submission");
    };
    reply
        .send(Ok(TurnInputSubmission::Started {
            user_item_uuid: None,
            root_turn_id: id.clone(),
            turn_id: id.clone(),
        }))
        .expect("reply to guardian submission");
    tx_event
        .send(turn_complete_event("prior-turn", Some("stale"), Some(9)))
        .await
        .expect("queue prior turn completion");
    tx_event
        .send(turn_complete_event(id.as_str(), Some("fresh"), Some(42)))
        .await
        .expect("queue submitted turn completion");

    let ReviewSessionResult {
        outcome,
        disposition,
        analytics: analytics_result,
    } = review.await.expect("review task should complete");
    let GuardianReviewSessionOutcome::Completed(Ok(last_agent_message)) = outcome else {
        panic!("expected submitted turn completion");
    };
    assert_eq!(
        last_agent_message.as_ref().map(GuardianReviewResponse::raw),
        Some("fresh")
    );
    assert_eq!(analytics_result.time_to_first_token_ms, Some(42));
    assert_eq!(disposition, SessionDisposition::Reusable);
}

#[tokio::test]
async fn run_review_removes_trunk_when_event_stream_is_broken() {
    let (mut review_session, tx_event, rx_sub) = test_review_session().await;
    let mut params = test_review_params().await;
    let parent = Arc::get_mut(&mut params.parent_session).expect("unshared parent session");
    parent.services.agents_md_manager = Arc::new(AgentsMdManager::new(SessionInstructions {
        user: Some(Instructions {
            text: "parent global instructions".to_string(),
            source: None,
        }),
        thread: Some(Instructions {
            text: "parent thread instructions".to_string(),
            source: None,
        }),
        ..Default::default()
    }));
    review_session.reuse_key = GuardianReviewSessionReuseKey::from_spawn_config(
        &params.spawn_config,
        params.parent_session.inherited_instructions().await,
        params
            .parent_session
            .clone_history()
            .await
            .history_version(),
        GuardianContextMode::Legacy,
    )
    .with_environments(params.parent_context.environments())
    .with_node_repl_policy(&params.node_repl_policy);
    let manager = Arc::new(prewarm_test_session(&params, review_session).await);
    let manager_for_review = Arc::clone(&manager);
    let review =
        tokio::spawn(async move { run_guardian_review_session(manager_for_review, params).await });
    let submission = rx_sub.recv().await.expect("guardian submission");
    let id = submission.id;
    let SubmissionOp::TurnInput { reply, .. } = submission.op else {
        panic!("expected turn-input submission");
    };
    reply
        .send(Ok(TurnInputSubmission::Started {
            user_item_uuid: None,
            root_turn_id: id.clone(),
            turn_id: id,
        }))
        .expect("reply to guardian submission");
    drop(tx_event);

    let (outcome, _) = review.await.expect("review task should complete");

    assert!(matches!(
        outcome,
        GuardianReviewSessionOutcome::Completed(Err(_))
    ));
    assert!(manager.trunk().await.is_none());
}

#[tokio::test]
async fn wait_for_guardian_review_ignores_prior_turn_errors() {
    let (review_session, tx_event, _rx_sub) = test_review_session().await;
    tx_event
        .send(Event {
            id: "prior-turn".to_string(),
            msg: EventMsg::Error(ErrorEvent {
                misalignment: None,
                message: "stale guardian error".to_string(),
                codex_error_info: None,
            }),
        })
        .await
        .expect("queue prior turn error");
    tx_event
        .send(turn_complete_event(
            "current-turn",
            /*last_agent_message*/ None,
            Some(42),
        ))
        .await
        .expect("queue current turn completion");

    let mut analytics_result = GuardianReviewAnalyticsResult::without_session();
    let codex_guardian_reviewer::ReviewTurnResult {
        outcome,
        disposition,
        turn_completed,
    } = wait_for_guardian_review(
        &review_session,
        "current-turn",
        codex_guardian_reviewer::ReviewDeadline::At(
            tokio::time::Instant::now() + Duration::from_secs(1),
        ),
        /*external_cancel*/ None,
        &mut analytics_result,
        /*deny_threshold_basis_points*/ None,
    )
    .await;

    let GuardianReviewSessionOutcome::Completed(Ok(last_agent_message)) = outcome else {
        panic!("expected current turn completion");
    };
    assert!(last_agent_message.is_none());
    assert_eq!(analytics_result.time_to_first_token_ms, Some(42));
    assert_eq!(disposition, SessionDisposition::Reusable);
    assert!(turn_completed);
}

#[tokio::test]
async fn wait_for_guardian_review_preserves_structured_session_error() {
    let (review_session, tx_event, _rx_sub) = test_review_session().await;
    tx_event
        .send(Event {
            id: "current-turn".to_string(),
            msg: EventMsg::Error(ErrorEvent {
                misalignment: None,
                message: "temporary failure".to_string(),
                codex_error_info: Some(CodexErrorInfo::ServerOverloaded),
            }),
        })
        .await
        .expect("queue guardian error");
    tx_event
        .send(turn_complete_event(
            "current-turn",
            /*last_agent_message*/ None,
            Some(42),
        ))
        .await
        .expect("queue current turn completion");

    let mut analytics_result = GuardianReviewAnalyticsResult::without_session();
    let codex_guardian_reviewer::ReviewTurnResult {
        outcome,
        disposition,
        turn_completed,
    } = wait_for_guardian_review(
        &review_session,
        "current-turn",
        codex_guardian_reviewer::ReviewDeadline::At(
            tokio::time::Instant::now() + Duration::from_secs(1),
        ),
        /*external_cancel*/ None,
        &mut analytics_result,
        /*deny_threshold_basis_points*/ None,
    )
    .await;

    let GuardianReviewSessionOutcome::SessionFailed {
        error, error_info, ..
    } = outcome
    else {
        panic!("expected structured session failure");
    };
    assert_eq!(error.to_string(), "temporary failure");
    assert_eq!(error_info, Some(CodexErrorInfo::ServerOverloaded));
    assert_eq!(disposition, SessionDisposition::Reusable);
    assert!(turn_completed);
}

#[test_case::test_case(CodexErrorInfo::ContextWindowExceeded, Some(ExhaustedReviewBudget::Detected), true; "local exhaustion asks the user")]
#[test_case::test_case(CodexErrorInfo::ContextWindowExceeded, None, false; "backend context limit denies")]
#[test_case::test_case(CodexErrorInfo::ContextWindowExceeded, Some(ExhaustedReviewBudget::Compacting), false; "compaction failure denies")]
#[test_case::test_case(CodexErrorInfo::ServerOverloaded, Some(ExhaustedReviewBudget::Detected), false; "unrelated server failure denies")]
fn optional_sync_verdict_falls_back_only_for_local_input_exhaustion(
    error_info: CodexErrorInfo,
    budget: Option<ExhaustedReviewBudget>,
    expect_user_approval: bool,
) {
    let turn = ReviewTurnResult {
        outcome: GuardianReviewSessionOutcome::SessionFailed {
            error: anyhow::anyhow!("review failed"),
            error_info: Some(error_info),
            retry_at: None,
        },
        disposition: SessionDisposition::Reusable,
        turn_completed: true,
    };
    let turn = finish_budgeted_verdict(turn, budget.as_ref());
    let completion = codex_guardian_reviewer::complete_review(
        turn.outcome.into(),
        &model_info_from_slug("active-model"),
        /*require_guardian*/ false,
        /*event*/ None,
        GuardianReviewAnalyticsResult::without_session(),
    );
    match completion.decision {
        None => assert!(expect_user_approval),
        Some(codex_protocol::protocol::ReviewDecision::Denied { .. }) => {
            assert!(!expect_user_approval)
        }
        other => panic!("unexpected review decision: {other:?}"),
    }
    assert_eq!(
        turn.disposition,
        if budget.is_some() {
            SessionDisposition::Discard
        } else {
            SessionDisposition::Reusable
        }
    );
}

#[tokio::test]
async fn wait_for_guardian_review_ignores_prior_turn_aborts() {
    let (review_session, tx_event, _rx_sub) = test_review_session().await;
    tx_event
        .send(turn_aborted_event("prior-turn"))
        .await
        .expect("queue prior turn abort");
    tx_event
        .send(turn_complete_event("current-turn", Some("fresh"), Some(42)))
        .await
        .expect("queue current turn completion");

    let mut analytics_result = GuardianReviewAnalyticsResult::without_session();
    let codex_guardian_reviewer::ReviewTurnResult {
        outcome,
        disposition,
        turn_completed,
    } = wait_for_guardian_review(
        &review_session,
        "current-turn",
        codex_guardian_reviewer::ReviewDeadline::At(
            tokio::time::Instant::now() + Duration::from_secs(1),
        ),
        /*external_cancel*/ None,
        &mut analytics_result,
        /*deny_threshold_basis_points*/ None,
    )
    .await;

    let GuardianReviewSessionOutcome::Completed(Ok(last_agent_message)) = outcome else {
        panic!("expected current turn completion");
    };
    assert_eq!(
        last_agent_message.as_ref().map(GuardianReviewResponse::raw),
        Some("fresh")
    );
    assert_eq!(analytics_result.time_to_first_token_ms, Some(42));
    assert_eq!(disposition, SessionDisposition::Reusable);
    assert!(turn_completed);
}

#[tokio::test]
async fn wait_for_guardian_review_timeout_drains_expected_turn_after_stale_terminal_event() {
    let (review_session, tx_event, rx_sub) = test_review_session().await;
    tx_event
        .send(turn_complete_event("prior-turn", Some("stale"), Some(9)))
        .await
        .expect("queue prior turn completion");
    let tx_interrupt_event = tx_event.clone();
    let interrupt_response = tokio::spawn(async move {
        let submission = rx_sub.recv().await.expect("interrupt submission");
        assert!(matches!(submission.op.as_protocol(), Some(Op::Interrupt)));
        tx_interrupt_event
            .send(turn_aborted_event("current-turn"))
            .await
            .expect("queue current turn abort");
    });

    let mut analytics_result = GuardianReviewAnalyticsResult::without_session();
    let codex_guardian_reviewer::ReviewTurnResult {
        outcome,
        disposition,
        turn_completed,
    } = wait_for_guardian_review(
        &review_session,
        "current-turn",
        codex_guardian_reviewer::ReviewDeadline::At(
            tokio::time::Instant::now() + Duration::from_millis(10),
        ),
        /*external_cancel*/ None,
        &mut analytics_result,
        /*deny_threshold_basis_points*/ None,
    )
    .await;

    interrupt_response
        .await
        .expect("interrupt response task should complete");
    assert!(matches!(outcome, GuardianReviewSessionOutcome::TimedOut));
    assert_eq!(disposition, SessionDisposition::Rollback);
    assert!(!turn_completed);
}

#[tokio::test]
async fn wait_for_guardian_review_cancel_drains_expected_turn_after_stale_terminal_event() {
    let (review_session, tx_event, rx_sub) = test_review_session().await;
    tx_event
        .send(turn_complete_event("prior-turn", Some("stale"), Some(9)))
        .await
        .expect("queue prior turn completion");
    let tx_interrupt_event = tx_event.clone();
    let interrupt_response = tokio::spawn(async move {
        let submission = rx_sub.recv().await.expect("interrupt submission");
        assert!(matches!(submission.op.as_protocol(), Some(Op::Interrupt)));
        tx_interrupt_event
            .send(turn_aborted_event("current-turn"))
            .await
            .expect("queue current turn abort");
    });
    let external_cancel = CancellationToken::new();
    external_cancel.cancel();

    let mut analytics_result = GuardianReviewAnalyticsResult::without_session();
    let codex_guardian_reviewer::ReviewTurnResult {
        outcome,
        disposition,
        turn_completed,
    } = wait_for_guardian_review(
        &review_session,
        "current-turn",
        codex_guardian_reviewer::ReviewDeadline::At(
            tokio::time::Instant::now() + Duration::from_secs(1),
        ),
        Some(&external_cancel),
        &mut analytics_result,
        /*deny_threshold_basis_points*/ None,
    )
    .await;

    interrupt_response
        .await
        .expect("interrupt response task should complete");
    assert!(matches!(outcome, GuardianReviewSessionOutcome::Aborted));
    assert_eq!(disposition, SessionDisposition::Rollback);
    assert!(!turn_completed);
}

#[tokio::test]
async fn interrupt_and_drain_turn_ignores_prior_turn_completion() {
    let (review_session, tx_event, _rx_sub) = test_review_session().await;
    tx_event
        .send(turn_complete_event("prior-turn", Some("stale"), Some(9)))
        .await
        .expect("queue prior turn completion");
    tx_event
        .send(turn_aborted_event("current-turn"))
        .await
        .expect("queue current turn abort");

    let cancellation = CancellationToken::new();
    cancellation.cancel();
    let result = wait_for_guardian_review(
        &review_session,
        "current-turn",
        codex_guardian_reviewer::ReviewDeadline::At(tokio::time::Instant::now()),
        Some(&cancellation),
        &mut GuardianReviewAnalyticsResult::without_session(),
        /*deny_threshold_basis_points*/ None,
    )
    .await;
    assert_eq!(result.disposition, SessionDisposition::Rollback);

    assert!(review_session.io.rx_event.try_recv().is_err());
}

// Reuse the existing in-memory reviewer fixture through the production prewarm path.
async fn prewarm_test_session(
    params: &GuardianReviewSessionParams,
    session: GuardianReviewSession,
) -> GuardianReviewSessionManager {
    let key = session.reuse_key.clone();
    let session = Arc::new(Mutex::new(Some(session)));
    let pool = GuardianReviewSessionManager::new(
        Arc::new(codex_guardian_reviewer::ReviewerTasks::default()),
        move |_, _, _, _, _| {
            let session = Arc::clone(&session);
            Box::pin(async move { Ok(session.lock().await.take().expect("one fixture spawn")) })
        },
    );
    params.parent_session.services.thread_extension_data.insert(
        codex_guardian_reviewer::ReviewerConfig::<Config>(
            crate::guardian::test_host::build_reviewer_config,
        ),
    );
    let context = setup::prepare_prewarm(
        Arc::clone(&params.parent_session),
        Arc::clone(params.parent_context.turn()),
        ReviewRetrieval::ConversationHistory,
    )
    .await
    .unwrap();
    pool.prewarm(Arc::new(context), key).await.unwrap();
    pool
}

#[tokio::test]
async fn parent_checkpoint_recovery_stops_after_one_restart() {
    let mut params = test_review_params().await;
    params.parent_history.replace(vec![
        serde_json::from_value(serde_json::json!({
            "type": "compaction", "id": "cmp-parent", "encrypted_content": "parent checkpoint"
        }))
        .unwrap(),
    ]);
    let spawns = Arc::new(std::sync::atomic::AtomicUsize::default());
    let observed_spawns = Arc::clone(&spawns);
    let pool = Arc::new(GuardianReviewSessionManager::new(
        Arc::new(codex_guardian_reviewer::ReviewerTasks::default()),
        move |_, key, _, _, _| {
            let spawns = Arc::clone(&spawns);
            Box::pin(async move {
                assert!(
                    spawns.fetch_add(/*val*/ 1, Ordering::SeqCst) < 2,
                    "recovery must not loop"
                );
                let (mut reviewer, _events, _submissions) = test_review_session().await;
                reviewer.reuse_key = key;
                reviewer.state.lock().await.conversation.complete_review(
                    GuardianTranscriptCursor {
                        parent_history_version: 0,
                        transcript_entry_count: 0,
                    },
                );
                // Every attempted reviewer loses its admitted evidence, including
                // the replacement. The second failure must be returned to the caller.
                reviewer
                    .session
                    .replace_history(Vec::new(), /*reference_context_item*/ None)
                    .await;
                Ok(reviewer)
            })
        },
    ));
    let (outcome, _) = setup::run_guardian_review_session(Arc::clone(&pool), params).await;
    assert!(matches!(
        outcome,
        GuardianReviewSessionOutcome::PromptBuildFailed(_)
    ));
    assert_eq!(observed_spawns.load(Ordering::SeqCst), 2);
    assert!(pool.trunk().await.is_none());
}

#[tokio::test]
async fn compaction_and_review_submissions_share_execution_observer() {
    let (review_session, events, submissions) = test_review_session().await;
    let child_session = Arc::clone(&review_session.session);
    let mut params = test_review_params().await;
    let expected_country = codex_protocol::RequestCountry::UNKNOWN;
    params.parent_context.request_country = expected_country.clone();
    params
        .spawn_config
        .features
        .enable(Feature::TokenBudget)
        .unwrap();
    params.spawn_config.model_auto_compact_token_limit = Some(0);
    params.spawn_config.token_budget = None;
    let turn = Arc::get_mut(&mut params.parent_context.turn).expect("unshared turn fixture");
    turn.configured_token_budget = None;
    turn.use_model_token_budget_defaults = false;
    let execution = codex_direct_tool_timing::ReviewExecution::default();
    execution.observe();
    params.parent_context.review_execution = Some(execution.clone());
    let review = tokio::spawn(async move {
        run_review_on_session(
            &review_session,
            &params,
            GuardianReviewSessionKind::TrunkReused,
            codex_guardian_reviewer::ReviewDeadline::At(
                tokio::time::Instant::now() + Duration::from_secs(30),
            ),
        )
        .await
    });
    let start = std::time::Instant::now();
    for (index, (left, right)) in [(10, 30), (40, 70)].into_iter().enumerate() {
        let submission = tokio::time::timeout(Duration::from_secs(10), submissions.recv())
            .await
            .expect("child submission deadline")
            .expect("child submission");
        if index == 0 {
            assert!(matches!(submission.op.as_protocol(), Some(Op::Compact)));
            assert_eq!(
                child_session.thread_config_snapshot().await.request_country,
                expected_country
            );
        } else {
            let SubmissionOp::TurnInput { reply, .. } = submission.op else {
                panic!("expected review input after compaction");
            };
            reply
                .send(Ok(TurnInputSubmission::Started {
                    user_item_uuid: None,
                    root_turn_id: submission.id.clone(),
                    turn_id: submission.id.clone(),
                }))
                .unwrap();
        }
        let pending = child_session
            .services
            .thread_extension_data
            .remove::<crate::turn_timing::review_execution::PendingReviewExecution>();
        let pending = pending.expect("instrumented child");
        assert_eq!(pending.0, execution);
        let child_start = start + Duration::from_millis(left);
        pending.0.started(child_start);
        pending
            .0
            .completed(child_start, start + Duration::from_millis(right));
        events
            .send(turn_complete_event(
                &submission.id,
                Some("complete"),
                /*time_to_first_token_ms*/ None,
            ))
            .await
            .unwrap();
    }
    let result = review.await.unwrap();
    assert!(matches!(
        result.outcome,
        GuardianReviewSessionOutcome::Completed(Ok(_))
    ));
    assert!(
        child_session
            .services
            .thread_extension_data
            .get::<crate::turn_timing::review_execution::PendingReviewExecution>()
            .is_none()
    );
    execution.seal();
    let end = start + Duration::from_millis(100);
    let totals = codex_utils_critical_path::CriticalPath::default()
        .auto_review(start, end, vec![execution])
        .durations(start, end);
    assert_eq!(totals.auto_review, Duration::from_millis(100));
    assert_eq!(totals.auto_review_overhead, Some(Duration::from_millis(50)));
}
