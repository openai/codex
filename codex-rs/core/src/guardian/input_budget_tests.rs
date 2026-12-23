//! Exercises reviewer history safety at cancellation and budget boundaries.

use super::*;
use crate::guardian::GuardianInput;
use crate::guardian::ShadowTranscript;
use crate::guardian::prompt::CollectedGuardianPrompt;
use codex_analytics::GuardianReviewSessionKind;
use codex_features::Feature;
use codex_guardian_context::ContextBudgeting;
use codex_guardian_context::ContextPresentation;
use codex_guardian_context::ContextProfile;
use codex_guardian_context::GuardianToolDescriptions;
use codex_guardian_context::PlannedAction;
use codex_guardian_context::PlannedActionKind;
use codex_guardian_context::SectionHistory;
use codex_guardian_context::TruncationObservation;
use codex_guardian_reviewer::GuardianReviewState;
use codex_guardian_reviewer::ReviewerSelection;
use codex_login::CodexAuth;
use codex_otel::MetricsClient;
use codex_otel::MetricsConfig;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::models::FunctionCallOutputPayload;
use codex_protocol::protocol::CodexErrorInfo;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::InternalSessionSource;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::TurnAbortReason;
use core_test_support::responses;
use opentelemetry_sdk::metrics::InMemoryMetricExporter;
use opentelemetry_sdk::metrics::data::AggregatedMetrics;
use opentelemetry_sdk::metrics::data::MetricData;
use pretty_assertions::assert_eq;
use std::sync::Arc;
use test_case::test_case;

#[tokio::test]
#[test_case(128_000; "accepted_input")]
#[test_case(1; "rejected_input")]
async fn finalization_exports_loss_totals_only_for_accepted_input(window: i64) {
    let metrics = MetricsClient::new(
        MetricsConfig::in_memory(
            "test",
            "codex-core",
            env!("CARGO_PKG_VERSION"),
            InMemoryMetricExporter::default(),
        )
        .with_runtime_reader(),
    )
    .unwrap();
    let (mut session, mut turn) = crate::session::tests::make_session_and_context().await;
    session.services.session_telemetry = session
        .services
        .session_telemetry
        .clone()
        .with_metrics(metrics.clone());
    Arc::make_mut(&mut turn.config).model_context_window = Some(window);
    let session = Arc::new(session);
    let step = session
        .capture_step_context(Arc::new(turn), &tokio_util::sync::CancellationToken::new())
        .await
        .unwrap();
    let mut context = required_context("required action".to_owned());
    // Composition and final selection can reduce the same component multiple times.
    context.truncations = [(256, 100), (64, 40), (16, 0)]
        .into_iter()
        .map(|(original_bytes, retained_bytes)| TruncationObservation {
            source: None,
            component: "conversation_transcript",
            original_bytes,
            retained_bytes,
        })
        .collect();
    let mut input = vec![TurnInput::UserInput {
        metadata: Default::default(),
        content: context
            .clone()
            .into_user_inputs()
            .unwrap()
            .into_iter()
            .map(ResolvedUserInput::from_client)
            .collect(),
        client_id: None,
    }];
    session
        .services
        .thread_extension_data
        .insert(PendingReviewContext {
            optional: Default::default(),
            context,
            elastic: None,
        });
    assert_eq!(
        finalize(&session, &step, &mut input, HistoryTruncation::Preserve)
            .await
            .is_ok(),
        window > 1,
    );
    // A second finalization has no pending input and must not emit the loss twice.
    if window > 1 {
        finalize(&session, &step, &mut input, HistoryTruncation::Preserve)
            .await
            .unwrap();
    }
    let snapshot = metrics.snapshot().unwrap();
    let mut counts = BTreeMap::new();
    let mut bytes = BTreeMap::new();
    for metric in snapshot
        .scope_metrics()
        .flat_map(opentelemetry_sdk::metrics::data::ScopeMetrics::metrics)
    {
        match metric.name() {
            codex_otel::GUARDIAN_REVIEW_TRUNCATION_METRIC => {
                let AggregatedMetrics::U64(MetricData::Sum(sum)) = metric.data() else {
                    panic!("expected loss counter");
                };
                for point in sum.data_points() {
                    let tags = point
                        .attributes()
                        .filter(|attr| matches!(attr.key.as_str(), "component" | "disposition"))
                        .map(|attr| (attr.key.as_str().to_owned(), attr.value.to_string()))
                        .collect::<BTreeMap<_, _>>();
                    counts.insert(tags, point.value());
                }
            }
            codex_otel::GUARDIAN_REVIEW_TRUNCATION_BYTES_METRIC => {
                let AggregatedMetrics::F64(MetricData::Histogram(histogram)) = metric.data() else {
                    panic!("expected loss histogram");
                };
                for point in histogram.data_points() {
                    let tags = point
                        .attributes()
                        .filter(|attr| {
                            matches!(
                                attr.key.as_str(),
                                "component" | "disposition" | "measurement"
                            )
                        })
                        .map(|attr| (attr.key.as_str().to_owned(), attr.value.to_string()))
                        .collect::<BTreeMap<_, _>>();
                    bytes.insert(tags, (point.count(), point.sum()));
                }
            }
            _ => {}
        }
    }
    let mut expected_counts = BTreeMap::new();
    let mut expected_bytes = BTreeMap::new();
    if window > 1 {
        for (disposition, original, retained) in
            [("omitted", 16.0, 0.0), ("truncated", 320.0, 140.0)]
        {
            let tags = BTreeMap::from([
                ("component".to_owned(), "conversation_transcript".to_owned()),
                ("disposition".to_owned(), disposition.to_owned()),
            ]);
            expected_counts.insert(tags.clone(), 1);
            for (measurement, value) in [
                ("original", original),
                ("retained", retained),
                ("omitted", original - retained),
            ] {
                let mut tags = tags.clone();
                tags.insert("measurement".to_owned(), measurement.to_owned());
                expected_bytes.insert(tags, (1, value));
            }
        }
    }
    assert_eq!((counts, bytes), (expected_counts, expected_bytes));
}

fn capture_review(
    history: &dyn SectionHistory,
    planned_action: Option<&PlannedAction>,
) -> CollectedGuardianPrompt {
    let profile = ContextProfile::synchronous();
    let sections =
        super::super::prompt::collect_guardian_context(codex_guardian_context::SectionInput {
            target: profile.target,
            history,
            transcript: &profile.transcript,
            is_selected_exec_output: None,
            root_conversation: &[],
            root_conversation_candidates: None,
            trusted_user_answers: &[],
            planned_action,
            permissions: None,
            previous_reviews: None,
            trusted_tool: None,
            trusted_skill_paths: &[],
            images: None,
            node_repl: None,
        })
        .expect("capture review evidence");
    CollectedGuardianPrompt {
        sections,
        profile,
        history_version: 0,
        review_context_revision: 0,
        session_id: "test-parent".into(),
        node_repl_evidence_sequence: 0,
    }
}

fn required_context(text: String) -> ComposedContext {
    let action = PlannedAction {
        arguments_truncated: false,
        tool_descriptions: None,
        kind: PlannedActionKind::Command { json: text },
        reason: None,
    };
    let capture = capture_review(&[], Some(&action));
    codex_guardian_context::prepare_context(
        std::borrow::Cow::Owned(capture.sections),
        &capture.profile,
        /*entry_number_offset*/ 0,
        ContextPresentation::SyncFull {
            session_id: &capture.session_id,
        },
        codex_guardian_context::ContextBudgeting::Fixed,
        &[],
    )
    .expect("prepare required context")
}

#[tokio::test]
async fn cancelled_startup_does_not_record_unselected_review_evidence() {
    let (session, turn, events) = crate::session::tests::make_session_and_context_with_rx().await;
    let context = required_context("unselected review evidence ".repeat(/*n*/ 10_000));
    let content = context
        .clone()
        .into_user_inputs()
        .unwrap()
        .into_iter()
        .map(ResolvedUserInput::from_client)
        .collect();
    session
        .services
        .thread_extension_data
        .insert(PendingReviewContext {
            optional: Default::default(),
            context,
            elastic: None,
        });
    session
        .set_session_startup_prewarm(
            crate::session::startup_prewarm::SessionStartupPrewarmHandle::new(
                tokio::spawn(std::future::pending()),
                /*warmup_claim*/ Arc::default(),
                std::time::Instant::now(),
                crate::client::WEBSOCKET_CONNECT_TIMEOUT,
                /*producer_span_link*/ None,
            ),
        )
        .await;
    session
        .spawn_agent_turn(
            turn,
            vec![TurnInput::UserInput {
                metadata: Default::default(),
                content,
                client_id: None,
            }],
        )
        .await;
    let started = tokio::time::timeout(std::time::Duration::from_secs(5), events.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(started.msg, EventMsg::TurnStarted(_)));
    session.abort_turn(TurnAbortReason::Interrupted).await;

    let history = session.clone_history().await;
    let recorded = history.raw_items().collect::<Vec<_>>();
    assert!(
        !serde_json::to_string(&recorded)
            .unwrap()
            .contains("unselected review evidence")
    );
    assert!(
        session
            .services
            .thread_extension_data
            .get::<PendingReviewContext>()
            .is_some()
    );
}

#[tokio::test]
async fn feasibility_rejects_required_evidence_inside_the_reserved_margin() {
    let (session, mut turn) = crate::session::tests::make_session_and_context().await;
    let context = required_context("required action".to_owned());
    let base = session.get_prompt_base_instructions().await;
    let prefix = codex_protocol::protocol::TruncationPolicy::Bytes(base.text.len()).token_budget();
    let model = Arc::make_mut(&mut Arc::make_mut(&mut turn.initial_settings).model_info);
    model.effective_context_window_percent = 100;
    Arc::make_mut(&mut turn.config).model_context_window =
        Some(i64::try_from(context.estimated_tokens() + prefix + 128).unwrap());
    session
        .services
        .thread_extension_data
        .insert(PendingReviewContext {
            optional: Default::default(),
            context,
            elastic: None,
        });

    assert!(check_pending(&session, &turn).await.is_err());
}

#[tokio::test]
async fn finalization_overflow_marks_the_reviewer_exhausted() {
    let (session, mut turn) = crate::session::tests::make_session_and_context().await;
    Arc::make_mut(&mut turn.config).model_context_window = Some(1);
    let session = Arc::new(session);
    let step = session
        .capture_step_context(Arc::new(turn), &tokio_util::sync::CancellationToken::new())
        .await
        .unwrap();
    let context = required_context("required action".to_owned());
    let mut input = vec![TurnInput::UserInput {
        metadata: Default::default(),
        content: context
            .clone()
            .into_user_inputs()
            .unwrap()
            .into_iter()
            .map(ResolvedUserInput::from_client)
            .collect(),
        client_id: None,
    }];
    session
        .services
        .thread_extension_data
        .insert(PendingReviewContext {
            optional: Default::default(),
            context,
            elastic: None,
        });

    assert!(
        finalize(&session, &step, &mut input, HistoryTruncation::Preserve)
            .await
            .is_err()
    );
    assert!(
        session
            .services
            .thread_extension_data
            .get::<super::super::request_budget::ExhaustedReviewBudget>()
            .is_some()
    );
}

fn optional_evidence(text: String) -> ResponseItem {
    ResponseItem::FunctionCallOutput {
        id: None,
        call_id: None,
        name: Some("evidence".into()),
        namespace: Some("guardian".into()),
        output: FunctionCallOutputPayload::from_text(text),
        internal_chat_message_metadata_passthrough: None,
    }
}

#[tokio::test]
async fn one_mail_batch_keeps_confirmed_assistant_delivery_even_if_older_mail_arrives_last() {
    let (session, turn) = crate::session::tests::make_session_and_context().await;
    let session = Arc::new(session);
    let turn_id = turn.sub_id.clone();
    let context = crate::guardian::GuardianReviewContext::from(Arc::new(turn));
    let (state, _) = GuardianReviewState::for_session(
        GuardianReviewSessionKind::TrunkNew,
        /*snapshot*/ None,
        ReviewerSelection::ReuseIfAvailable,
        /*parent_compaction*/ None,
    );
    let state = Arc::new(tokio::sync::Mutex::new(state));
    let review = async |id: &str| {
        let history = session.conversation_history_snapshot().await;
        let capture = crate::guardian::prompt::collect_guardian_prompt_items_with_parent_turn(
            &session,
            crate::guardian::prompt::GuardianTranscriptHistory::Actor(
                history.as_ref(),
                codex_guardian_context::HistoryScope::ShadowMail,
            ),
            Some(&context),
            Default::default(),
            crate::guardian::GuardianApprovalRequest::RequestPermissions {
                id: id.to_owned(),
                environment_id: codex_exec_server::LOCAL_ENVIRONMENT_ID.to_owned(),
                turn_id: turn_id.clone(),
                reason: None,
                permissions: Default::default(),
            },
            /*is_selected_exec_output*/ None,
            /*reviewed_node_repl_evidence_sequence*/ 0,
        )
        .await
        .unwrap();
        let transcript = Arc::new(ShadowTranscript {
            capture,
            state: Arc::clone(&state),
        });
        let mut mail = codex_protocol::protocol::InterAgentCommunication::new(
            codex_protocol::AgentPath::try_from("/root/review").unwrap(),
            codex_protocol::AgentPath::root(),
            Vec::new(),
            "Review this action.".to_owned(),
            /*trigger_turn*/ true,
        );
        mail.id = Some(session.context_ids.next_item("amsg"));
        (mail, transcript)
    };
    let (first, older) = review("first").await;
    let (recording, _) =
        session.record_delivered_assistant_message(codex_history::RetainedUserMessage {
            origin: codex_history::UserInputOrigin::User,
            turn_id: turn_id.clone(),
            message_id: Some("send".to_owned()),
            text: "May I publish?".to_owned(),
            complete: true,
            phase: None,
        });
    recording.await.unwrap();
    let (second, newer) = review("second").await;
    assert_eq!(older.position(), newer.position());
    assert!(older.capture.review_context_revision < newer.capture.review_context_revision);
    let pending = [
        (second.id.as_deref().unwrap(), &newer),
        (first.id.as_deref().unwrap(), &older),
    ];
    for mail in [&second, &first] {
        session
            .input_queue
            .enqueue_mailbox_communication(mail.clone().into(), Default::default());
    }
    let batch = session.input_queue.drain_mailbox();
    let mail: Vec<_> = batch.iter().map(|entry| &*entry.communication).collect();
    assert_eq!(mail, [&second, &first]);
    let selected = ShadowTranscript::latest_for_mail(&mail, "/root/review", pending.into_iter())
        .expect("one transcript for the two reviews");
    assert!(Arc::ptr_eq(&selected, &newer));
}

#[tokio::test]
async fn mail_retry_requires_posts_but_can_defer_history() -> anyhow::Result<()> {
    let (session, turn) = crate::session::tests::make_session_and_context().await;
    let session = Arc::new(session);
    let step = session
        .capture_step_context(Arc::new(turn), &tokio_util::sync::CancellationToken::new())
        .await?;
    let (state, _) = GuardianReviewState::for_session(
        GuardianReviewSessionKind::TrunkNew,
        /*snapshot*/ None,
        ReviewerSelection::ReuseIfAvailable,
        /*parent_compaction*/ None,
    );
    let evidence = optional_evidence("Staging checks passed".into());
    let transcript = Arc::new(ShadowTranscript {
        capture: capture_review(&[evidence], /*planned_action*/ None),
        state: Arc::new(tokio::sync::Mutex::new(state)),
    });

    // This batch of mail fits on its own and leaves no room for the transcript.
    let limit = effective_input_token_limit(
        &step.settings.model_info,
        step.turn.config.model_context_window,
    );
    let existing =
        existing_review_tokens(&session, &step, Vec::new(), /*pending_call*/ None).await?;
    let available = limit - super::super::request_budget::INPUT_TOKEN_MARGIN - existing;
    let overflow = Err(CodexErrorInfo::ContextWindowExceeded);
    for (mail_tokens, truncation, outcome, progress) in [
        (
            available + 1,
            HistoryTruncation::Allow,
            overflow.clone(),
            None,
        ),
        (available, HistoryTruncation::Preserve, overflow, None),
        (available, HistoryTruncation::Allow, Ok(()), None),
        (available / 2, HistoryTruncation::Preserve, Ok(()), Some(1)),
    ] {
        let mut input = GuardianInput::Mail {
            transcript: Some(Arc::clone(&transcript)),
            mail_tokens,
            posts: Some(OptionalReviewInputs::default()),
        };
        let result = input.finalize(&session, &step, truncation).await;
        assert_eq!(result.map_err(|e| e.to_codex_protocol_error()), outcome);
        let cursor = transcript.state.lock().await.conversation.cursor();
        assert_eq!(cursor.map(|c| c.transcript_entry_count), progress);
        let history = session.clone_history().await;
        assert_eq!(history.annotated_items().is_empty(), progress.is_none());
    }
    // Fill the remaining window with mail. Reusing the admitted capture should
    // neither add an empty delta nor request compaction for its framing.
    let window = session.clone_history().await;
    let history = window
        .clone()
        .for_prompt_annotated(
            &step.settings.model_info.input_modalities,
            session.services.image_store.as_ref(),
        )
        .await;
    let existing = existing_review_tokens(&session, &step, history, /*pending_call*/ None).await?;
    let available = limit - super::super::request_budget::INPUT_TOKEN_MARGIN - existing;
    let mut repeat = GuardianInput::Mail {
        transcript: Some(transcript),
        mail_tokens: available,
        posts: Some(OptionalReviewInputs::default()),
    };
    repeat
        .finalize(&session, &step, HistoryTruncation::Preserve)
        .await?;
    assert_eq!(
        session.clone_history().await.annotated_items(),
        window.annotated_items()
    );

    // A warning could fit, but the subscribed post is one token over budget.
    let mut stop = optional_evidence(format!("Stop the release. {}", "x".repeat(1024)));
    stop.set_id(Some(session.context_ids.next_item("fco")));
    Session::stamp_response_item_for_history(&mut stop, &step.turn.sub_id);
    let mut pending = GuardianInput::Mail {
        transcript: None,
        mail_tokens: available + 1 - review_input_tokens(&stop),
        posts: Some(OptionalReviewInputs {
            items: vec![stop.clone()],
            has_more: false,
        }),
    };
    for truncation in [HistoryTruncation::Preserve, HistoryTruncation::Allow] {
        assert!(matches!(
            pending.finalize(&session, &step, truncation).await,
            Err(error) if matches!(error.details(), CodexErrorDetails::ContextWindowExceeded)
        ));
    }
    // After older history is cleared, retry must still deliver the original post.
    session
        .replace_history(Vec::new(), /*reference_context_item*/ None)
        .await;
    pending
        .finalize(&session, &step, HistoryTruncation::Allow)
        .await?;
    let history = session.clone_history().await;
    assert_eq!(history.raw_items().collect::<Vec<_>>(), [&stop]);
    Ok(())
}

#[test]
fn omitted_inputs_only_require_room_for_the_notice() {
    let context = required_context("release".into());
    let item = optional_evidence("x".repeat(1024));
    let notice = ContextualUserFragment::into(GuardianBudgetOmission);
    let available = 2 * review_input_tokens(&item) + review_input_tokens(&notice);
    let inputs = OptionalReviewInputs {
        items: vec![item.clone(), item],
        has_more: true,
    };
    assert_eq!(
        inputs
            .select(available, HistoryTruncation::Preserve, &context)
            .unwrap(),
        (2, Some(notice.clone()))
    );
    assert!(matches!(
        inputs.select(available - 1, HistoryTruncation::Preserve, &context),
        Err(error) if matches!(error.details(), CodexErrorDetails::ContextWindowExceeded)
    ));
    assert_eq!(
        inputs
            .select(available - 1, HistoryTruncation::Allow, &context)
            .unwrap(),
        (1, Some(notice))
    );
}

#[test]
fn deferred_inbox_reuses_the_actions_omission_notice() {
    let context = ComposedContext::for_pending_action(
        PlannedAction {
            kind: PlannedActionKind::Command {
                json: "release".into(),
            },
            tool_descriptions: GuardianToolDescriptions::new(
                Some(&"x".repeat(4_000)),
                /*connector*/ None,
            ),
            reason: None,
            arguments_truncated: false,
        },
        /*permissions*/ None,
        ContextBudgeting::Fixed,
        /*frame_native_agent_actions*/ false,
    )
    .unwrap();
    let budget = RequestBudget {
        max_input_tokens: context.estimated_tokens() - 1,
        existing_context_tokens: 0,
    };
    let context = PreparedReviewContext::Fixed(context)
        .enforce_budget(budget, HistoryTruncation::Allow)
        .unwrap();
    let inputs = OptionalReviewInputs {
        items: vec![optional_evidence("deferred".into())],
        has_more: false,
    };
    assert_eq!(
        inputs
            .select(/*available*/ 0, HistoryTruncation::Allow, &context)
            .unwrap(),
        (0, None)
    );
}

#[tokio::test]
#[test_case(false; "all_inputs_fit_after_compaction")]
#[test_case(true; "defer_overflow_with_a_notice")]
async fn optional_inputs_survive_a_budget_retry(overflow: bool) {
    core_test_support::skip_if_no_network!();
    let server = responses::start_mock_server().await;
    let mock = responses::mount_sse_sequence(
        &server,
        vec![
            responses::sse(vec![
                serde_json::json!({
                    "type": "response.output_item.done",
                    "item": {"type": "compaction", "encrypted_content": "review checkpoint"}
                }),
                responses::ev_completed("compact"),
            ]),
            responses::sse(vec![
                responses::ev_assistant_message("verdict", r#"{"outcome":"deny"}"#),
                responses::ev_completed("review"),
            ]),
        ],
    )
    .await;
    let (session, mut turn, events) =
        crate::session::tests::make_session_and_context_with_auth_and_config_and_rx(
            CodexAuth::create_dummy_chatgpt_auth_for_testing(),
            Vec::new(),
            |config| {
                config.model_provider.base_url = Some(format!("{}/v1", server.uri()));
                config.model_provider.supports_websockets = false;
                config.chatgpt_base_url = server.uri();
                config.features.disable(Feature::TokenBudget).unwrap();
                config.model_context_window = Some(128_000);
                config.model_auto_compact_token_limit = Some(128_000);
                // Exercise the aggregate budget without independently truncating a post.
                config.tool_output_token_limit = Some(128_000);
            },
        )
        .await;
    Arc::get_mut(&mut turn).unwrap().session_source =
        SessionSource::Internal(InternalSessionSource::Guardian);

    // History alone fits. Adding the first unread post forces the review budget retry.
    let limit = effective_input_token_limit(turn.model_info(), turn.config.model_context_window);
    let padding = "x".repeat(limit * 5 / 2);
    let old = responses::ev_assistant_message("old", &format!("previous verdict {padding}"));
    session
        .replace_history(
            vec![serde_json::from_value(old["item"].clone()).unwrap()],
            /*reference_context_item*/ None,
        )
        .await;
    let original = format!("unread post: approved {padding} only on staging");
    let mut items = vec![optional_evidence(original.clone())];
    if overflow {
        // Even after compaction, the second post won't fit. The third must not skip ahead.
        items.extend([
            optional_evidence(format!("unread post: second {padding}")),
            optional_evidence("unread post: last".into()),
        ]);
    }
    let attachments = &session.services.thread_extension_data;
    attachments.insert(PendingReviewContext {
        optional: OptionalReviewInputs {
            items,
            has_more: false,
        },
        context: required_context("publish to staging".into()),
        elastic: None,
    });
    session
        .spawn_agent_turn(
            turn,
            vec![TurnInput::UserInput {
                metadata: Default::default(),
                content: vec![ResolvedUserInput::text("pending".into())],
                client_id: None,
            }],
        )
        .await;
    loop {
        let event = tokio::time::timeout(std::time::Duration::from_secs(30), events.recv())
            .await
            .expect("review stalled")
            .unwrap();
        match event.msg {
            EventMsg::TurnComplete(_) => break,
            event @ (EventMsg::Error(_) | EventMsg::TurnAborted(_)) => panic!("{event:?}"),
            _ => {}
        }
    }

    let requests = mock.requests();
    let [compact, review] = requests.as_slice() else {
        panic!(
            "expected compaction followed by review, got {} requests",
            requests.len()
        );
    };
    assert!(!compact.inputs_of_type("compaction_trigger").is_empty());
    assert!(compact.body_contains_text("previous verdict"));
    assert!(!compact.body_contains_text("unread post:"));
    assert!(!compact.body_contains_text("publish to staging"));

    assert!(review.body_contains_text("review checkpoint"));
    let input = review.input();
    let evidence = input
        .iter()
        .position(|item| item["output"].as_str() == Some(original.as_str()))
        .expect("the review should include the complete first post");
    let action = input
        .iter()
        .position(|item| item.to_string().contains("publish to staging"))
        .expect("the review should include the required action");
    assert!(evidence < action);
    let notice = input.iter().position(|item| {
        item.to_string()
            .contains(GuardianBudgetOmission::type_markers().0)
    });
    assert_eq!(notice.is_some(), overflow);
    if let Some(notice) = notice {
        assert!(evidence < notice && notice < action);
    }
    assert_eq!(review.inputs_of_type("function_call_output").len(), 1);
    assert_eq!(attachments.get::<AdmittedReviewInputs>().unwrap().0, 1);
    assert!(attachments.get::<PendingReviewContext>().is_none());
}

#[tokio::test]
#[test_case(ContextBudgeting::Fixed; "fixed")]
#[test_case(ContextBudgeting::Elastic; "elastic")]
async fn compacted_review_restores_originals_once_and_persists_the_request_prefix(
    budgeting: ContextBudgeting,
) {
    const LARGE_INSTRUCTION_REPEATS: usize = 224;
    let instruction = "Do not publish. ".repeat(match budgeting {
        ContextBudgeting::Fixed => 1,
        ContextBudgeting::Elastic => LARGE_INSTRUCTION_REPEATS,
    });
    let (session, turn) = crate::session::tests::make_session_and_context().await;
    let session = Arc::new(session);
    let step = session
        .capture_step_context(Arc::new(turn), &tokio_util::sync::CancellationToken::new())
        .await
        .unwrap();
    session
        .record_user_prompt_and_emit_turn_item(
            &step.turn,
            &step.settings.model_info,
            &[ResolvedUserInput::text(instruction.clone())],
            /*client_id*/ None,
            crate::session::UserInputMetadata {
                acceptance_order: Some(0),
                ..Default::default()
            },
            codex_thread_store::PersistContext::Standard,
        )
        .await
        .expect("record review input");
    // A snapshot captured under an earlier elastic policy can exceed the fixed
    // per-instruction limit. It must still be restored as one delivery.
    const SENDER_PADDING_BYTES: usize = 4_000;
    let sender = match budgeting {
        ContextBudgeting::Fixed => {
            format!("Sender: staging only. {}", "x".repeat(SENDER_PADDING_BYTES))
        }
        ContextBudgeting::Elastic => "Sender: staging only.".to_owned(),
    };
    let mut history = session.clone_history().await;
    history.replay_annotated_item(
        &ResponseItemEnvelope {
            item: optional_evidence("Inspect.".to_owned()),
            metadata: Some(codex_history::CodexHarnessMetadata {
                sender_user_messages: Some(Box::new(codex_history::SenderUserMessages {
                    receiver_turn_id: step.turn.sub_id.clone(),
                    receiver_message_id: "delivery".to_owned(),
                    text: sender.clone(),
                })),
                ..Default::default()
            }),
        },
        step.settings.model_info.truncation_policy.into(),
    );
    let collected = super::super::prompt::collect_guardian_prompt_items_with_parent_turn(
        &session,
        super::super::prompt::GuardianTranscriptHistory::Retained(
            history.conversation_history_snapshot().as_ref(),
        ),
        /*parent_context*/ None,
        super::super::ApprovalRequestReasons {
            approval: None,
            retry: None,
        },
        super::super::GuardianApprovalRequest::RequestPermissions {
            id: "review".to_owned(),
            environment_id: "local".to_owned(),
            turn_id: "parent".to_owned(),
            reason: None,
            permissions: Default::default(),
        },
        /*is_selected_exec_output*/ None,
        /*reviewed_node_repl_evidence_sequence*/ 0,
    )
    .await
    .unwrap();
    let context = codex_guardian_context::prepare_context(
        std::borrow::Cow::Owned(collected.sections),
        &collected.profile,
        /*entry_number_offset*/ 0,
        ContextPresentation::SyncFull {
            session_id: &collected.session_id,
        },
        budgeting,
        &[],
    )
    .unwrap();
    let elastic = (budgeting == ContextBudgeting::Elastic)
        .then(core_test_support::guardian::elastic_budget_config);
    step.turn.extension_data.insert(RetainedReviewContext {
        context: context.retained_instructions(),
        elastic,
        history_version: session.clone_history().await.history_version(),
    });
    // Simulate a reviewer compaction that discarded the earlier user-message block.
    session
        .replace_history(vec![], /*reference_context_item*/ None)
        .await;
    let mut prompt = build_prompt(
        vec![],
        &step,
        Some(session.get_prompt_base_instructions().await),
    );
    let metadata = session
        .responses_metadata(&step, CodexResponsesRequestKind::Turn)
        .await;
    super::super::request_budget::prepare_prompt(&session, &mut prompt, &step, &metadata)
        .await
        .unwrap();
    let restored = serde_json::to_string(&prompt.input).unwrap();
    assert_eq!(restored.matches(sender.as_str()).count(), 1);
    assert!(restored.contains("Do not publish."));
    assert_eq!(
        restored.contains("<truncated"),
        budgeting == ContextBudgeting::Elastic
    );
    let persisted = session
        .clone_history()
        .await
        .for_prompt(
            &step.settings.model_info.input_modalities,
            session.services.image_store.as_ref(),
        )
        .await;
    assert_eq!(prompt.input, persisted);
    assert!(
        persisted
            .iter()
            .all(crate::context::is_guardian_context_message)
    );
    assert!(
        !persisted
            .iter()
            .any(crate::context::is_user_authorization_message)
    );
    super::super::request_budget::prepare_prompt(&session, &mut prompt, &step, &metadata)
        .await
        .unwrap();
    assert_eq!(prompt.input, persisted);
}
