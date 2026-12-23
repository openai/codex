use super::*;
use crate::realtime_history::RealtimeHistoryState;
use crate::realtime_history::handoff::PreparedRealtimeInput;
use crate::session::InputOrigin;
use crate::session::UserInputMetadata;
use crate::session::tests::attach_thread_persistence;
use crate::session::tests::make_session_and_context;
use crate::session::turn_recording::record_pending_input;
use codex_extension_api::ExtensionData;
use codex_extension_api::NativeRealtimeOrigin;
use codex_extension_api::TurnItemContributor;
use codex_protocol::ResponseItemId;
use codex_protocol::items::AgentMessageContent;
use codex_protocol::protocol::ItemCompletedEvent;
use codex_protocol::protocol::ItemStartedEvent;
use codex_protocol::protocol::RealtimeConversationStartedEvent;
use codex_protocol::protocol::RealtimeConversationVersion;
use codex_protocol::protocol::RealtimeHandoffRequested;
use futures::FutureExt;
use pretty_assertions::assert_eq;
use std::sync::Arc;
use tracing_subscriber::prelude::*;

fn reserve_realtime_handoff(session: &mut Session) -> PreparedRealtimeInput {
    let mut history = RealtimeHistoryState::default();
    history.frame_enrollment = Some(true);
    history.observe(&EventMsg::RealtimeConversationStarted(
        RealtimeConversationStartedEvent {
            realtime_session_id: Some("call".to_string()),
            version: RealtimeConversationVersion::V2,
        },
    ));
    let handoff = history
        .prepare_handoff(&RealtimeHandoffRequested {
            handoff_id: "handoff".to_string(),
            item_id: "item".to_string(),
            input_transcript: "voice prompt".to_string(),
            active_transcript: Vec::new(),
        })
        .unwrap();
    assert!(history.reserve_handoff(handoff.id));
    session.realtime_history = Some(tokio::sync::Mutex::new(history));
    handoff
}

#[tokio::test]
#[expect(
    clippy::await_holding_invalid_type,
    reason = "Record the input under the session lock, then block acceptance on realtime history."
)]
async fn cancelling_handoff_after_seal_requires_recovery() {
    let (mut session, turn) = make_session_and_context().await;
    attach_thread_persistence(&mut session).await;
    let handoff = reserve_realtime_handoff(&mut session);
    let mut item =
        session.response_item_from_user_input(&[ResolvedUserInput::text(handoff.input.clone())]);
    item.set_id(Some(ResponseItemId::for_admitted_user_input(handoff.id)));
    item.set_turn_id_if_missing(&turn.sub_id);

    let (envelope, guard) = session
        .record_realtime_handoff_input(
            &mut *session.state.lock().await,
            &turn.sub_id,
            item.into(),
            &handoff,
            /*settings_event*/ None,
            turn.model_info().truncation_policy.into(),
        )
        .await
        .unwrap();

    // Cancel while acceptance is waiting to record the committed handoff ID.
    let _history = session.realtime_history.as_ref().unwrap().lock().await;
    let finish = session.finish_realtime_handoff(&handoff, &envelope, guard);
    assert!(finish.now_or_never().is_none());
    assert!(session.turn_starts_closed());
}

#[tokio::test]
async fn failed_realtime_receipt_preserves_sibling_input_before_sampling() {
    // The fixture has no live thread, so committing a reserved handoff fails.
    let (mut session, turn_context) = make_session_and_context().await;
    let handoff = reserve_realtime_handoff(&mut session);
    let sibling_id = uuid::Uuid::now_v7();
    let input = |text, id, realtime_handoff_id| TurnInput::UserInput {
        content: vec![ResolvedUserInput::text(text)],
        client_id: None,
        metadata: UserInputMetadata {
            user_item_uuid: Some(id),
            realtime_handoff_id,
            native_realtime_origin: if realtime_handoff_id.is_some() {
                NativeRealtimeOrigin::Voice {
                    media_call_id: "rtc_a".to_owned(),
                }
            } else {
                NativeRealtimeOrigin::Typed
            },
            ..Default::default()
        },
    };
    let session = Arc::new(session);
    let turn_context = Arc::new(turn_context);
    let error = run_turn(
        Arc::clone(&session),
        Arc::clone(&turn_context),
        vec![
            input(handoff.input, handoff.id, Some(handoff.id)),
            input(
                "typed sibling".to_string(),
                sibling_id,
                /*realtime_handoff_id*/ None,
            ),
        ],
        &mut McpStartupRequirements::default(),
        /*prewarmed_client_session*/ None,
        CancellationToken::new(),
    )
    .await
    .expect_err("a turn with an unconfirmed handoff must fail before sampling");
    assert!(error.to_string().contains("accept realtime handoff"));
    assert_eq!(
        InputOrigin::for_tools(&turn_context),
        NativeRealtimeOrigin::Typed
    );

    let sibling = ResponseItemId::for_admitted_user_input(sibling_id);
    let voice = ResponseItemId::for_admitted_user_input(handoff.id);
    let history = session.clone_history().await;
    let recorded: Vec<_> = history
        .raw_items()
        .filter_map(ResponseItem::id)
        .filter(|id| *id == &sibling || *id == &voice)
        .collect();
    assert_eq!(recorded, vec![&sibling]);
}

#[tokio::test]
async fn agent_mail_clears_native_realtime_origin() {
    use codex_protocol::AgentPath;
    use codex_protocol::protocol::InterAgentCommunication;

    let (session, turn) = make_session_and_context().await;
    InputOrigin::Accepted(NativeRealtimeOrigin::Voice {
        media_call_id: "rtc_a".to_owned(),
    })
    .record(&turn);
    let mail = InterAgentCommunication::new(
        AgentPath::root().join("worker").unwrap(),
        AgentPath::root(),
        Vec::new(),
        "Follow up tomorrow.".to_owned(),
        /*trigger_turn*/ false,
    );
    session
        .record_inter_agent_communication(&turn, turn.model_info(), mail)
        .await;
    assert_eq!(
        InputOrigin::for_tools(&turn),
        NativeRealtimeOrigin::Ambiguous,
    );
}

/// Additional input from the same call keeps the origin. Mixing two calls
/// irreversibly invalidates that origin, even if the first call speaks again.
#[tokio::test]
async fn accepted_native_realtime_origin_cannot_switch_voice_sessions() {
    let (session, turn_context) = make_session_and_context().await;
    let session = Arc::new(session);
    let turn_context = Arc::new(turn_context);
    let model_info = &turn_context.initial_settings.model_info;
    let voice = NativeRealtimeOrigin::Voice {
        media_call_id: "rtc_a".to_owned(),
    };
    let other = NativeRealtimeOrigin::Voice {
        media_call_id: "rtc_b".to_owned(),
    };
    for (origin, expected) in [
        (voice.clone(), voice.clone()),
        (voice.clone(), voice.clone()),
        (other, NativeRealtimeOrigin::Ambiguous),
        (voice, NativeRealtimeOrigin::Ambiguous),
    ] {
        record_pending_input(
            &session,
            &turn_context,
            model_info,
            TurnInput::UserInput {
                content: vec![ResolvedUserInput::text("prompt".to_owned())],
                client_id: None,
                metadata: UserInputMetadata {
                    native_realtime_origin: origin,
                    ..Default::default()
                },
            },
            Vec::new(),
            PersistContext::SteeredUserInput,
        )
        .await
        .unwrap();
        assert_eq!(InputOrigin::for_tools(&turn_context), expected);
    }
}

/// Speech can reach history before the initial handoff and between attempts.
#[tokio::test]
async fn realtime_sampling_pairs_history_with_confirmed_input() {
    let (session, turn) = make_session_and_context().await;
    let transcript = async |call: &str, text: &str| {
        let item =
            session.response_item_from_user_input(&[ResolvedUserInput::text(text.to_owned())]);
        session
            .record_input_item(
                &turn,
                turn.model_info(),
                codex_history::ResponseItemEnvelope::new(item),
                InputOrigin::transcript(Some(call)),
            )
            .await
            .unwrap();
    };
    transcript("rtc_a", "today").await;
    let unconfirmed = SamplingInput::capture(&session, &turn).await;
    let voice = NativeRealtimeOrigin::Voice {
        media_call_id: "rtc_a".to_owned(),
    };
    session
        .record_user_prompt_and_emit_turn_item(
            &turn,
            turn.model_info(),
            &[ResolvedUserInput::text("request".to_owned())],
            /*client_id*/ None,
            UserInputMetadata {
                native_realtime_origin: voice.clone(),
                ..Default::default()
            },
            PersistContext::Standard,
        )
        .await
        .unwrap();
    let initial = SamplingInput::capture(&session, &turn).await;
    transcript("rtc_b", "tomorrow").await;
    let retry = SamplingInput::capture(&session, &turn).await;

    for (snapshot, expected_text, expected_origin) in [
        (unconfirmed, vec!["today"], NativeRealtimeOrigin::Ambiguous),
        (initial, vec!["today", "request"], voice),
        (
            retry,
            vec!["today", "request", "tomorrow"],
            NativeRealtimeOrigin::Ambiguous,
        ),
    ] {
        let prompt = snapshot
            .history
            .for_prompt(
                &turn.model_info().input_modalities,
                session.services.image_store.as_ref(),
            )
            .await;
        assert_eq!(legacy_notify_input_messages(&prompt), expected_text);
        assert_eq!(snapshot.native_realtime_origin, expected_origin);
    }
}

#[tokio::test]
async fn realtime_handoff_cannot_confirm_mixed_or_unknown_early_speech() {
    for conflicting in [Some("rtc_b"), None] {
        let (_, turn) = make_session_and_context().await;
        InputOrigin::transcript(Some("rtc_a")).record(&turn);
        InputOrigin::transcript(conflicting).record(&turn);
        InputOrigin::Accepted(NativeRealtimeOrigin::Voice {
            media_call_id: "rtc_a".to_owned(),
        })
        .record(&turn);
        assert_eq!(
            InputOrigin::for_tools(&turn),
            NativeRealtimeOrigin::Ambiguous
        );
    }
}

struct RewriteAgentMessageContributor;

impl TurnItemContributor for RewriteAgentMessageContributor {
    fn contribute<'a>(
        &'a self,
        _thread_store: &'a ExtensionData,
        _turn_store: &'a ExtensionData,
        item: &'a mut TurnItem,
    ) -> codex_extension_api::ExtensionFuture<'a, Result<(), String>> {
        Box::pin(async move {
            if let TurnItem::AgentMessage(agent_message) = item {
                agent_message.phase = Some(codex_protocol::models::MessagePhase::Commentary);
                agent_message.content = vec![AgentMessageContent::Text {
                    text: "<proposed_plan>\n- Verify the cache\n</proposed_plan>\nplan contributed assistant text".to_string(),
                }];
            }
            Ok(())
        })
    }
}

fn assistant_output_text(text: &str) -> ResponseItem {
    ResponseItem::Message {
        status: None,
        encrypted_content: None,
        id: Some(ResponseItemId::with_suffix("msg", "1")),
        role: "assistant".to_string(),
        content: vec![ContentItem::OutputText {
            annotations: None,
            logprobs: None,
            text: text.to_string(),
        }],
        phase: None,
        internal_chat_message_metadata_passthrough: None,
    }
}

#[test]
fn post_sampling_token_estimate_is_disabled_by_always_on_sinks() {
    let feedback = codex_feedback::CodexFeedback::new();
    let subscriber = tracing_subscriber::registry()
        .with(feedback.logger_layer())
        .with(tracing_subscriber::fmt::layer().with_filter(codex_state::log_db::default_filter()));

    static METADATA: tracing::Metadata<'static> = tracing::metadata! {
        name: "post sampling token estimate filter probe",
        target: POST_SAMPLING_TOKEN_ESTIMATE_TARGET,
        level: tracing::Level::TRACE,
        fields: &["turn_id", "estimated_token_count", "message"],
        callsite: &CALLSITE,
        kind: tracing::metadata::Kind::EVENT.hint(),
    };
    static CALLSITE: tracing::callsite::DefaultCallsite =
        tracing::callsite::DefaultCallsite::new(&METADATA);

    assert!(tracing::Subscriber::register_callsite(&subscriber, &METADATA).is_never());
}

#[tokio::test]
async fn plan_mode_uses_contributed_turn_item_for_last_agent_message() {
    let (mut session, mut turn_context) = crate::session::tests::make_session_and_context().await;
    crate::session::tests::update_turn_settings_for_test(&mut turn_context, |settings| {
        crate::session::tests::update_selected_settings_for_test(settings, |selected| {
            selected.collaboration_mode.mode = ModeKind::Plan;
        });
    });
    let mut builder = codex_extension_api::ExtensionRegistryBuilder::new();
    builder.turn_item_contributor(Arc::new(RewriteAgentMessageContributor));
    session.services.extensions = Arc::new(builder.build());
    let mut state =
        PlanModeStreamState::new(&session.context_ids, /*unfinished_plan_id*/ None);
    let mut last_agent_message = AssistantMessages::default();
    let item = assistant_output_text("original assistant text");

    let step_context = StepContext::for_test(Arc::new(turn_context));
    let handled = handle_assistant_item_done_in_plan_mode(
        &session,
        &step_context,
        &item,
        &mut state,
        /*previously_active_item*/ None,
        &mut last_agent_message,
        /*moderation*/ None,
    )
    .await;

    assert!(handled);
    assert_eq!(
        last_agent_message.trailing_commentary.as_deref(),
        Some("plan contributed assistant text")
    );
    assert_eq!(last_agent_message.final_answer, None);
}

/// A model retry can reuse an unfinished plan. A later completion must use its own ID.
#[tokio::test]
async fn plan_attempts_only_reuse_unfinished_item_ids() {
    let (session, turn, events) = crate::session::tests::make_session_and_context_with_rx().await;
    let mut first =
        PlanModeStreamState::new(&session.context_ids, /*unfinished_plan_id*/ None).plan_item_state;
    let first_id = first.item_id.clone();
    first.start(&session, &turn).await;
    first.push_delta(&session, &turn, "Partial").await;

    let mut retry =
        PlanModeStreamState::new(&session.context_ids, first.unfinished_id()).plan_item_state;
    retry.start(&session, &turn).await;
    retry.push_delta(&session, &turn, "Plan A").await;
    retry
        .complete_with_text(&session, &turn, "Plan A".into())
        .await;
    retry
        .complete_with_text(&session, &turn, "Repeated A".into())
        .await;

    let mut next =
        PlanModeStreamState::new(&session.context_ids, retry.unfinished_id()).plan_item_state;
    next.start(&session, &turn).await;
    next.push_delta(&session, &turn, "Plan B").await;
    next.complete_with_text(&session, &turn, "Plan B".into())
        .await;

    let mut observed = Vec::new();
    while let Ok(event) = events.try_recv() {
        match event.msg {
            EventMsg::ItemStarted(ItemStartedEvent {
                item: TurnItem::Plan(plan),
                ..
            }) => {
                observed.push(("start", plan.id, plan.text));
            }
            EventMsg::PlanDelta(event) => observed.push(("delta", event.item_id, event.delta)),
            EventMsg::ItemCompleted(ItemCompletedEvent {
                item: TurnItem::Plan(plan),
                ..
            }) => {
                observed.push(("complete", plan.id, plan.text));
            }
            _ => {}
        }
    }
    let next_id = next.item_id;
    assert_eq!(
        uuid::Uuid::parse_str(&first_id).unwrap().get_version_num(),
        7
    );
    assert_ne!(first_id, next_id);
    assert_eq!(
        observed,
        vec![
            ("start", first_id.clone(), String::new()),
            ("delta", first_id.clone(), "Partial".into()),
            ("start", first_id.clone(), String::new()),
            ("delta", first_id.clone(), "Plan A".into()),
            ("complete", first_id, "Plan A".into()),
            ("start", next_id.clone(), String::new()),
            ("delta", next_id.clone(), "Plan B".into()),
            ("complete", next_id, "Plan B".into()),
        ],
    );
}

#[test]
fn realtime_user_verification_notice_excludes_request_payload() {
    let event = EventMsg::ElicitationRequest(codex_protocol::approvals::ElicitationRequestEvent {
        turn_id: None,
        server_name: "private-server-name".to_string(),
        environment_id: None,
        id: codex_protocol::mcp::RequestId::String("private-request-id".to_string()),
        request: codex_protocol::approvals::ElicitationRequest::UserVerification {
            meta: None,
            title: "private-title".to_string(),
            description: "private-description".to_string(),
            challenge: "private-challenge".to_string(),
        },
    });
    assert_eq!(
        realtime_text_for_event(&event),
        Some(RealtimeEventText::Handoff(
            "<user_verification_notice>User verification is required. Please respond in the app.</user_verification_notice>".to_string(),
            None,
        )),
    );
}

#[tokio::test]
async fn file_image_model_downshift_uses_the_incoming_turn_gate() {
    use codex_history::CodexHarnessMetadata;
    use codex_history::PreviousTurnSettings;
    use codex_protocol::models::FunctionCallOutputContentItem;
    use codex_protocol::models::FunctionCallOutputPayload;
    use codex_protocol::models::ImageDetail;
    use codex_protocol::models::ImageReference;
    use codex_utils_output_truncation::TruncationPolicy;

    let (session, mut turn) = make_session_and_context().await;
    crate::session::tests::update_turn_settings_for_test(&mut turn, |settings| {
        let model = Arc::make_mut(&mut settings.model_info);
        model.slug = "gpt-5.2".to_string();
        model.context_window = Some(5_000);
        model.effective_context_window_percent = 100;
    });
    session
        .set_previous_turn_settings(Some(PreviousTurnSettings {
            model: "gpt-5.4".to_string(),
            comp_hash: None,
            cyber_access_program: None,
            realtime_active: None,
        }))
        .await;
    let mut items = [ResponseItemEnvelope {
        item: ResponseItem::FunctionCallOutput {
            id: None,
            call_id: Some("view".to_string()),
            name: None,
            namespace: None,
            output: FunctionCallOutputPayload::from_content_items(vec![
                FunctionCallOutputContentItem::InputImage {
                    image: ImageReference::File {
                        file_id: "preview".to_string(),
                    },
                    detail: Some(ImageDetail::Original),
                },
            ]),
            internal_chat_message_metadata_passthrough: None,
        },
        metadata: Some(CodexHarnessMetadata {
            prepared_file_image_dimensions: [("preview".into(), (320, 320))].into(),
            ..Default::default()
        }),
    }];
    session
        .state
        .lock()
        .await
        .history
        .record_annotated_items(&mut items, TruncationPolicy::Tokens(100_000));
    assert!(session.get_total_token_usage().await > 5_000);
    Arc::make_mut(&mut turn.config)
        .features
        .enable(Feature::FileImageTokenAccounting)
        .unwrap();
    let session = Arc::new(session);
    let turn = Arc::new(turn);
    let mut client = session.services.model_client.new_session();
    assert!(
        !maybe_run_previous_model_inline_compact(
            &session,
            &turn,
            &mut client,
            &CancellationToken::new()
        )
        .await
        .unwrap()
    );
}
