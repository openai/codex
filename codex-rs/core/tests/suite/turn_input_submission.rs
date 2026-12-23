use assert_matches::assert_matches;
use codex_core::NotSubmittedReason;
use codex_core::PromptCacheTtl;
use codex_core::RecoverTurnRequest;
use codex_core::StartIfIdleSubmission;
use codex_core::StartThreadOptions;
use codex_core::SteerSubmission;
use codex_core::TurnInput;
use codex_core::TurnInputRequest;
use codex_core::TurnInputSubmission;
use codex_core::TurnStartOptions;
use codex_core::WithTurnExtensionData;
use codex_core::config::Constrained;
use codex_core::context::ContextualUserFragment;
use codex_core::context::InternalContextSource;
use codex_core::context::InternalModelContextFragment;
use codex_core::turn_milestones::AssistantText;
use codex_core::turn_milestones::MilestoneSourceId;
use codex_core::turn_milestones::MilestoneWatches;
use codex_core::turn_milestones::TurnMilestoneWatches;
use codex_extension_api::ExtensionData;
use codex_extension_api::ExtensionDataInit;
use codex_extension_api::ExtensionFuture;
use codex_extension_api::ExtensionRegistryBuilder;
use codex_extension_api::TurnItemContributor;
use codex_extension_api::TurnLifecycleContributor;
use codex_extension_api::TurnStartAdmission;
use codex_features::Feature;
use codex_protocol::AgentPath;
use codex_protocol::config_types::CollaborationMode;
use codex_protocol::config_types::ModeKind;
use codex_protocol::config_types::Settings;
use codex_protocol::items::AgentMessageContent;
use codex_protocol::items::FunctionCallOutputKind;
use codex_protocol::items::TurnItem;
use codex_protocol::protocol::AdditionalContextEntry;
use codex_protocol::protocol::AdditionalContextKind;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::InterAgentCommunication;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use codex_protocol::protocol::ThreadSettingsOverrides;
use codex_protocol::protocol::TurnEnvironmentRequests;
use codex_protocol::protocol::TurnEnvironmentSelections;
use codex_protocol::turn_input::AnnotatedResponseItem;
use codex_protocol::turn_input::ResponseItemAnnotations;
use codex_protocol::turn_input::TurnAttribution;
use codex_protocol::user_input::UserInput;
use core_test_support::ThreadIdle;
use core_test_support::responses;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_response_created;
use core_test_support::streaming_sse::StreamingSseChunk;
use core_test_support::streaming_sse::start_streaming_sse_server;
use core_test_support::submit_thread_settings;
use core_test_support::test_codex::local;
use core_test_support::test_codex::local_request;
use core_test_support::test_codex::test_codex;
use core_test_support::wait_for_event;
use core_test_support::wait_for_event_match;
use core_test_support::wait_for_successful_turn;
use pretty_assertions::assert_eq;
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use test_case::test_case;
use tokio::sync::Barrier;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::time::timeout;

#[tokio::test]
async fn hosted_agent_message_without_parent_turn_has_unknown_predecessors() -> anyhow::Result<()> {
    let server = responses::start_mock_server().await;
    let response = responses::mount_sse_once(&server, responses::sse_completed("response")).await;
    let test = test_codex()
        .with_config(|config| config.model_provider.include_internal_metadata = true)
        .build_with_auto_env(&server)
        .await?;
    let request = TurnInputRequest::new(TurnInput::InterAgentCommunication(
        InterAgentCommunication::new(
            AgentPath::try_from("/root/worker").expect("valid worker path"),
            AgentPath::root(),
            Vec::new(),
            "Continue the work.".to_owned(),
            /*trigger_turn*/ true,
        ),
    ));
    test.codex.start_or_steer_turn(request).await?;
    wait_for_successful_turn(&test.codex).await;
    responses::assert_predecessors(
        &response.single_request().body_json(),
        /*expected*/ None,
    )?;
    Ok(())
}

#[derive(Clone, Copy)]
enum FirstText {
    Delta,
    Seed,
    ItemFlush,
    ResponseFlush,
}

#[tokio::test]
#[test_case(FirstText::Delta; "delta after native text in previous response")]
#[test_case(FirstText::Seed; "seed without a delta")]
#[test_case(FirstText::ItemFlush; "buffered until item completion")]
#[test_case(FirstText::ResponseFlush; "buffered until response completion")]
async fn host_observes_first_matching_text_milestone_at_publication(
    publication: FirstText,
) -> anyhow::Result<()> {
    const BUFFERED: &str = "<oai-mem-"; // Partial citation buffered by the parser.
    const NATIVE_ITEM: &str = "native-message";
    let delta = matches!(publication, FirstText::Delta);
    let seed = match publication {
        FirstText::Delta => "skip",
        FirstText::Seed => "visible",
        FirstText::ItemFlush | FirstText::ResponseFlush => BUFFERED,
    };
    let added = responses::ev_message_item_added("message", seed);
    let mut initial = Vec::new();
    // The delta and response-flush cases first learn their response ID at completion.
    if !matches!(publication, FirstText::Delta | FirstText::ResponseFlush) {
        initial.push(ev_response_created("response"));
    }
    let completed = ev_completed("response");
    let (matching, remaining) = match publication {
        FirstText::Delta => {
            initial.push(added);
            (
                vec![responses::ev_output_text_delta("visible")],
                vec![
                    responses::ev_output_text_delta("visible"),
                    responses::ev_assistant_message("message", "skipvisiblevisible"),
                    completed,
                ],
            )
        }
        FirstText::Seed => {
            initial.push(responses::ev_message_item_added("first", "skip"));
            (
                vec![responses::ev_assistant_message("first", "skip"), added],
                vec![responses::ev_assistant_message("message", seed), completed],
            )
        }
        FirstText::ItemFlush => {
            initial.push(added);
            // Only the flushed delta qualifies.
            let done = responses::ev_assistant_message("message", &format!("{BUFFERED}tail"));
            (vec![done], vec![completed])
        }
        FirstText::ResponseFlush => {
            initial.push(added);
            (vec![completed], vec![])
        }
    };
    let (publish, publication_gate) = oneshot::channel();
    let (finish, finish_gate) = oneshot::channel();
    let mut chunks = vec![
        StreamingSseChunk {
            gate: None,
            body: responses::sse(initial),
        },
        StreamingSseChunk {
            gate: Some(publication_gate),
            body: responses::sse(matching),
        },
    ];
    let response_open = !remaining.is_empty();
    if response_open {
        chunks.push(StreamingSseChunk {
            gate: Some(finish_gate),
            body: responses::sse(remaining),
        });
    }
    let mut streams = Vec::new();
    if delta {
        // This assistant item is emitted by a native tool. Its text would match
        // the predicate, and its response ID must never be used in the next round.
        streams.push(vec![StreamingSseChunk {
            gate: None,
            body: responses::sse(vec![
                ev_response_created("previous"),
                responses::ev_function_call(
                    NATIVE_ITEM,
                    "send_message_to_user_async",
                    r#"{"message":"visible"}"#,
                ),
                ev_completed("previous"),
            ]),
        }]);
    }
    streams.push(chunks);
    let (server, _) = start_streaming_sse_server(streams).await;
    let test = test_codex()
        .with_config(move |config| {
            assert!(config.features.enable(Feature::CriticalPathTiming).is_ok());
            if delta {
                assert!(
                    config
                        .features
                        .enable(Feature::SendMessageToUserAsync)
                        .is_ok()
                );
            }
        })
        .build_with_streaming_server(&server)
        .await?;
    let (observations, mut receiver) = mpsc::unbounded_channel();
    let mut extensions = ExtensionDataInit::new();
    extensions.insert(TurnMilestoneWatches::new(
        MilestoneWatches {
            assistant_text: Some(AssistantText::new(|candidate| {
                matches!(candidate.text, "visible" | BUFFERED)
            })),
            direct_apps_tool_start: None,
        },
        move |observation| {
            let _ = observations.send(observation);
        },
    ));
    let TurnInputSubmission::Started { turn_id, .. } = test
        .codex
        .start_or_steer_turn(WithTurnExtensionData::new(
            user_message_request("hello"),
            extensions,
        ))
        .await?
    else {
        anyhow::bail!("input must start a turn");
    };

    if delta {
        wait_for_event(&test.codex, |event| {
            matches!(event, EventMsg::ItemCompleted(event)
                if matches!(&event.item, TurnItem::AgentMessage(message) if message.id == NATIVE_ITEM))
        })
        .await;
    }
    let seeded_item_id = if matches!(publication, FirstText::Seed) {
        "first"
    } else {
        "message"
    };
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::ItemStarted(event)
            if matches!(&event.item, TurnItem::AgentMessage(message) if message.id == seeded_item_id))
    })
    .await;
    assert!(receiver.try_recv().is_err());
    let released_at = std::time::Instant::now();
    publish.send(()).expect("publication gated");
    let observation = timeout(Duration::from_secs(5), receiver.recv())
        .await?
        .expect("milestone at publication");
    assert!(observation.cutoff >= released_at);
    assert_eq!(observation.turn_id, turn_id);
    assert_eq!(
        observation.source,
        MilestoneSourceId::AssistantText {
            response_id: (!delta).then(|| "response".to_owned()),
            item_id: "message".to_owned(),
        }
    );
    assert!(observation.critical_path.durations().is_some());
    if response_open {
        finish.send(()).expect("response completion gated");
    }
    wait_for_successful_turn(&test.codex).await;
    assert!(receiver.try_recv().is_err());
    Ok(())
}

#[derive(Clone, Copy)]
enum FinalizedText {
    AfterEmptyStart,
    Interrupted,
    Contributed,
    PlanMode,
}

#[derive(Default)]
struct TestAssistantTextContributor {
    completing: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

impl TurnLifecycleContributor for TestAssistantTextContributor {
    fn on_item_completed<'a>(
        &'a self,
        _thread_store: &'a ExtensionData,
        _turn_store: &'a ExtensionData,
        item: &'a TurnItem,
    ) -> ExtensionFuture<'a, ()> {
        Box::pin(async move {
            if matches!(item, TurnItem::AgentMessage(message) if message.id == "message") {
                self.completing.notify_one();
                self.release.notified().await;
            }
        })
    }
}

impl TurnItemContributor for TestAssistantTextContributor {
    fn contribute<'a>(
        &'a self,
        _thread_store: &'a ExtensionData,
        _turn_store: &'a ExtensionData,
        item: &'a mut TurnItem,
    ) -> ExtensionFuture<'a, Result<(), String>> {
        Box::pin(async move {
            if let TurnItem::AgentMessage(message) = item {
                message.content = vec![AgentMessageContent::Text {
                    text: "visible".to_owned(),
                }];
            }
            Ok(())
        })
    }
}

#[tokio::test]
#[test_case(FinalizedText::AfterEmptyStart; "after empty start")]
#[test_case(FinalizedText::Interrupted; "interrupted before publication")]
#[test_case(FinalizedText::Contributed; "contributor replaces suppressed text")]
#[test_case(FinalizedText::PlanMode; "plan content is excluded")]
async fn host_observes_finalized_text_milestone(publication: FinalizedText) -> anyhow::Result<()> {
    let plan_mode = matches!(publication, FinalizedText::PlanMode);
    let contributed = matches!(publication, FinalizedText::Contributed);
    let mut events = vec![ev_response_created("response")];
    if plan_mode {
        let plan = "<proposed_plan>\nraw text\n</proposed_plan>\n";
        events.extend([
            responses::ev_message_item_added("plan", plan),
            responses::ev_assistant_message("plan", plan),
        ]);
    }
    let (seed, finalized) = if contributed {
        ("raw text", "raw text")
    } else {
        ("", "visible")
    };
    events.push(responses::ev_message_item_added("message", seed));
    if contributed {
        events.push(responses::ev_output_text_delta("raw text"));
    }
    events.extend([
        responses::ev_assistant_message("message", finalized),
        ev_completed("response"),
    ]);
    let server = responses::start_mock_server().await;
    responses::mount_sse_once(&server, responses::sse(events)).await;
    let contributor = Arc::new(TestAssistantTextContributor::default());
    let mut registry = ExtensionRegistryBuilder::new();
    registry.turn_lifecycle_contributor(contributor.clone());
    if contributed {
        registry.turn_item_contributor(contributor.clone());
    }
    let test = test_codex()
        .with_extensions(Arc::new(registry.build()))
        .build_with_auto_env(&server)
        .await?;
    let mut request = user_message_request("hello");
    if plan_mode {
        let mut collaboration_mode = test.codex.config_snapshot().await.collaboration_mode;
        collaboration_mode.mode = ModeKind::Plan;
        request = request.with_thread_settings(ThreadSettingsOverrides {
            collaboration_mode: Some(collaboration_mode),
            ..Default::default()
        });
    }
    let (texts, mut candidates) = mpsc::unbounded_channel();
    let (observations, mut receiver) = mpsc::unbounded_channel();
    let mut extensions = ExtensionDataInit::new();
    extensions.insert(TurnMilestoneWatches::new(
        MilestoneWatches {
            assistant_text: Some(AssistantText::new(move |candidate| {
                let _ = texts.send(candidate.text.to_owned());
                candidate.text == "visible"
            })),
            direct_apps_tool_start: None,
        },
        move |observation| {
            let _ = observations.send(observation);
        },
    ));
    let TurnInputSubmission::Started { turn_id, .. } = test
        .codex
        .start_or_steer_turn(WithTurnExtensionData::new(request, extensions))
        .await?
    else {
        anyhow::bail!("input must start a turn");
    };

    timeout(Duration::from_secs(5), contributor.completing.notified()).await?;
    if !contributed {
        assert!(receiver.try_recv().is_err(), "completion is still blocked");
    }
    if matches!(publication, FinalizedText::Interrupted) {
        test.codex.submit(Op::Interrupt).await?;
        wait_for_event(&test.codex, |event| {
            matches!(event, EventMsg::TurnAborted(_))
        })
        .await;
        assert!(receiver.try_recv().is_err());
        return Ok(());
    }
    let released_at = std::time::Instant::now();
    contributor.release.notify_one();
    wait_for_event(&test.codex, |event| {
        let item = match event {
            EventMsg::ItemStarted(event) if contributed => &event.item,
            EventMsg::ItemCompleted(event) if !contributed => &event.item,
            _ => return false,
        };
        matches!(item, TurnItem::AgentMessage(message) if matches!(
            message.content.as_slice(), [AgentMessageContent::Text { text }] if text == "visible"
        ))
    })
    .await;
    let observation = timeout(Duration::from_secs(5), receiver.recv())
        .await?
        .expect("published text");
    assert_eq!(candidates.try_recv()?, "visible");
    assert_eq!(observation.cutoff < released_at, contributed);
    assert_eq!(observation.turn_id, turn_id);
    assert_eq!(
        observation.source,
        MilestoneSourceId::AssistantText {
            response_id: Some("response".to_owned()),
            item_id: "message".to_owned(),
        }
    );
    wait_for_successful_turn(&test.codex).await;
    assert!(receiver.try_recv().is_err());
    Ok(())
}

#[tokio::test]
async fn host_prompt_cache_ttl_applies_only_to_the_started_turn() -> anyhow::Result<()> {
    let server = responses::start_mock_server().await;
    let test = test_codex().build_with_auto_env(&server).await?;
    for (prompt_cache_ttl, expected) in [
        (Some(PromptCacheTtl::TwelveHours), Some("12h")),
        (None, None),
        (Some(PromptCacheTtl::ThirtyMinutes), Some("30m")),
    ] {
        let response = responses::mount_sse_once(&server, responses::sse_completed("cache")).await;
        test.codex
            .start_or_steer_turn(user_message_request("hello").on_start(TurnStartOptions {
                prompt_cache_ttl,
                ..Default::default()
            }))
            .await?;
        wait_for_event(&test.codex, |event| {
            matches!(event, EventMsg::TurnComplete(_))
        })
        .await;
        assert_eq!(
            response
                .single_request()
                .body_json()
                .get("prompt_cache_options"),
            expected
                .map(|ttl| serde_json::json!({ "ttl": ttl }))
                .as_ref(),
        );
    }
    Ok(())
}

/// Accepted steering changes future captures, while rejected input and automatic starts
/// preserve the policy belonging to each turn.
#[tokio::test]
async fn turn_extension_data_is_captured_for_automatic_turns() -> anyhow::Result<()> {
    let (release_initial, initial_gate) = oneshot::channel();
    let (release_automatic, automatic_gate) = oneshot::channel();
    let (server, _completions) = start_streaming_sse_server(vec![
        vec![StreamingSseChunk {
            gate: Some(initial_gate),
            body: responses::sse_completed("initial"),
        }],
        vec![StreamingSseChunk {
            gate: None,
            body: responses::sse_completed("steered"),
        }],
        vec![StreamingSseChunk {
            gate: Some(automatic_gate),
            body: responses::sse_completed("automatic"),
        }],
    ])
    .await;
    let mock = responses::start_mock_server().await;
    let test = test_codex().build_with_auto_env(&mock).await?;
    let mut config = test.config.clone();
    config.model_provider.base_url = Some(format!("{}/v1", server.uri()));
    let mut initial = ExtensionDataInit::new();
    initial.insert("original".to_owned());
    let thread = test
        .thread_manager
        .start_thread(StartThreadOptions {
            turn_extension_init: initial,
            environments: Some(vec![test.executor_environment().request()]),
            ..StartThreadOptions::new(config)
        })
        .await?
        .thread;
    let TurnInputSubmission::Started { turn_id, .. } =
        submit_user_message(&thread, "start").await?
    else {
        anyhow::bail!("first input must start a turn");
    };
    server.wait_for_request_count(/*count*/ 1).await;
    assert_eq!(
        thread.current_turn_extension_data::<String>(&turn_id).await,
        Some(Arc::new("original".to_owned()))
    );
    let mut next = ExtensionDataInit::new();
    next.insert("next".to_owned());
    assert_matches!(
        thread
            .start_or_steer_turn(WithTurnExtensionData::new(
                user_message_request("steer"),
                next
            ))
            .await?,
        TurnInputSubmission::Steered { turn_id: actual, root_turn_id: root, user_item_uuid: Some(_) }
            if actual == turn_id && root == turn_id
    );
    let mut rejected = ExtensionDataInit::new();
    rejected.insert("rejected".to_owned());
    assert_eq!(
        thread
            .steer_turn(
                WithTurnExtensionData::new(user_message_request("wrong turn"), rejected),
                "another-turn".to_owned(),
            )
            .await?,
        SteerSubmission::NotSubmitted {
            reason: NotSubmittedReason::ExpectedTurnMismatch {
                expected: "another-turn".to_owned(),
                actual: turn_id.clone(),
            },
        }
    );
    assert_eq!(
        thread.current_turn_extension_data::<String>(&turn_id).await,
        Some(Arc::new("original".to_owned()))
    );
    assert_eq!(
        thread
            .config_snapshot()
            .await
            .turn_extension_init
            .get::<String>(),
        Some(Arc::new("next".to_owned()))
    );
    release_initial
        .send(())
        .expect("initial response is waiting");
    wait_for_event(&thread, |event| matches!(event, EventMsg::TurnComplete(_))).await;
    thread
        .submit(Op::InterAgentCommunication {
            communication: InterAgentCommunication::new(
                AgentPath::try_from("/root/worker").expect("valid sender path"),
                AgentPath::root(),
                Vec::new(),
                "automatic wake".to_owned(),
                /*trigger_turn*/ true,
            ),
            start_options: Default::default(),
        })
        .await?;
    let automatic_id = wait_for_event_match(&thread, |event| match event {
        EventMsg::TurnStarted(started) => Some(started.turn_id.clone()),
        _ => None,
    })
    .await;
    server.wait_for_request_count(/*count*/ 3).await;
    let captured = thread
        .current_turn_extension_data::<String>(&automatic_id)
        .await;
    assert_ne!(automatic_id, turn_id);
    assert_eq!(captured, Some(Arc::new("next".to_owned())));
    assert_eq!(
        thread.current_turn_extension_data::<String>(&turn_id).await,
        None
    );
    // Clearing future data must not change the automatic turn that already captured it.
    thread
        .update_thread_settings(WithTurnExtensionData::new(
            ThreadSettingsOverrides::default(),
            ExtensionDataInit::new(),
        ))
        .await?;
    assert_eq!(
        thread
            .config_snapshot()
            .await
            .turn_extension_init
            .get::<String>(),
        None
    );
    assert_eq!(
        thread
            .current_turn_extension_data::<String>(&automatic_id)
            .await,
        captured
    );
    release_automatic
        .send(())
        .expect("automatic response is waiting");
    wait_for_event(&thread, |event| matches!(event, EventMsg::TurnComplete(_))).await;
    assert_eq!(server.requests().await.len(), 3);
    server.shutdown().await;
    Ok(())
}

#[derive(Debug, Default)]
pub(super) struct TestAdmission(
    pub(super) AtomicBool,
    pub(super) tokio::sync::watch::Sender<()>,
);

impl TurnStartAdmission for TestAdmission {
    fn admit_turn_start(&self) -> Option<Box<dyn Send>> {
        if self.0.load(Ordering::SeqCst) {
            None
        } else {
            Some(Box::new(()))
        }
    }

    fn admission_updates(&self) -> Option<tokio::sync::watch::Receiver<()>> {
        Some(self.1.subscribe())
    }
}

#[test_case(false; "queued_mail")]
#[test_case(true; "persisted_root_mail")]
#[tokio::test]
async fn host_drain_rejects_turn_start_paths_without_recording_input(
    persisted_root_mail: bool,
) -> anyhow::Result<()> {
    let server = responses::start_mock_server().await;
    let response = responses::mount_sse_sequence(
        &server,
        vec![
            responses::sse_completed("resumed"),
            responses::sse_completed("allowed"),
        ],
    )
    .await;
    let admission = Arc::new(TestAdmission(
        AtomicBool::new(true),
        tokio::sync::watch::channel(()).0,
    ));
    let mut extensions = ExtensionRegistryBuilder::new();
    extensions.turn_start_admission(admission.clone());
    extensions.thread_lifecycle_contributor(Arc::new(ThreadIdle));
    let test = test_codex()
        .with_model("gpt-5.4")
        .with_model_info_override("gpt-5.4", |model| {
            model.multi_agent_version = Some(codex_protocol::protocol::MultiAgentVersion::V2);
        })
        .with_extensions(Arc::new(extensions.build()))
        .with_config(|config| {
            config
                .features
                .disable(Feature::MultiAgentV2)
                .expect("select multi-agent version from model metadata");
            config
                .features
                .enable(Feature::WakeOnAgentMessages)
                .expect("enable agent-message wakes");
        })
        .build_with_auto_env(&server)
        .await?;
    assert_eq!(
        test.codex
            .start_or_steer_turn(user_message_request("rejected direct input"))
            .await?,
        TurnInputSubmission::NotSubmitted {
            reason: NotSubmittedReason::ServerDraining
        },
    );
    for request in [
        user_message_request("rejected queued input"),
        TurnInputRequest::user_input(Vec::new()),
        TurnInputRequest::new(TurnInput::ResponseItem(responses::user_message_item(
            "rejected continuation",
        ))),
    ] {
        assert_eq!(
            test.codex.start_turn_if_idle(request).await?,
            StartIfIdleSubmission::NotSubmitted {
                reason: NotSubmittedReason::ServerDraining
            },
        );
    }
    assert!(response.requests().is_empty());
    let communication = InterAgentCommunication::new(
        AgentPath::root().join("worker").expect("valid worker path"),
        AgentPath::root(),
        Vec::new(),
        "mail received while admission is paused".to_owned(),
        /*trigger_turn*/ false,
    );
    if persisted_root_mail {
        test.codex
            .inject_response_items_with_retention(vec![communication.to_model_input_item()])
            .await?;
    } else {
        test.codex
            .submit(Op::InterAgentCommunication {
                communication,
                start_options: TurnStartOptions::default(),
            })
            .await?;
    }
    // Fence the mailbox dispatch so the first wake has already been rejected.
    test.codex
        .update_thread_settings(ThreadSettingsOverrides::default())
        .await?;
    assert!(response.requests().is_empty());

    admission.0.store(false, Ordering::SeqCst);
    admission.1.send_replace(());
    // Reopening alone must deliver the queued mail, without another input or turn.
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    ThreadIdle::wait(&test.codex).await;
    assert!(
        response
            .single_request()
            .body_contains_text("mail received while admission is paused")
    );
    assert_eq!(
        response
            .single_request()
            .inputs_of_type("agent_message")
            .len(),
        1
    );

    test.codex
        .start_turn_if_idle(user_message_request("allowed input"))
        .await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    ThreadIdle::wait(&test.codex).await;
    let requests = response.requests();
    assert_eq!(requests.len(), 2);
    let request = &requests[1];
    assert!(request.body_contains_text("allowed input"));
    assert!(!request.body_contains_text("rejected direct input"));
    assert!(!request.body_contains_text("rejected queued input"));
    assert!(!request.body_contains_text("rejected continuation"));

    Ok(())
}

#[tokio::test]
async fn host_drain_allows_spawned_agent_input_but_not_automatic_work() -> anyhow::Result<()> {
    let server = responses::start_mock_server().await;
    let response = responses::mount_sse_once(&server, responses::sse_completed("child")).await;
    let mut extensions = ExtensionRegistryBuilder::new();
    extensions.turn_start_admission(Arc::new(TestAdmission(
        AtomicBool::new(true),
        tokio::sync::watch::channel(()).0,
    )));
    let test = test_codex()
        .with_extensions(Arc::new(extensions.build()))
        .build_with_auto_env(&server)
        .await?;
    let child = test
        .thread_manager
        .start_thread(StartThreadOptions {
            session_source: Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id: test.session_configured.thread_id,
                depth: 1,
                agent_path: None,
                agent_nickname: None,
                agent_role: None,
            })),
            ..test.start_thread_options().await
        })
        .await?
        .thread;
    for request in [
        user_message_request("queued child input"),
        TurnInputRequest::user_input(Vec::new()),
    ] {
        assert_eq!(
            child.start_turn_if_idle(request).await?,
            StartIfIdleSubmission::NotSubmitted {
                reason: NotSubmittedReason::ServerDraining
            },
        );
    }
    assert_eq!(
        child
            .start_or_steer_turn(user_message_request("external child input"))
            .await?,
        TurnInputSubmission::NotSubmitted {
            reason: NotSubmittedReason::ServerDraining
        },
    );
    // A remote agent submission has not already been admitted by this host,
    // even when its caller supplies parent lineage.
    assert_eq!(
        child
            .start_or_steer_turn(
                TurnInputRequest::new(TurnInput::InterAgentCommunication(
                    InterAgentCommunication::new(
                        AgentPath::root(),
                        AgentPath::try_from("/root/worker").expect("valid agent path"),
                        Vec::new(),
                        "agent input while draining".to_string(),
                        /*trigger_turn*/ true,
                    ),
                ))
                .on_start(TurnStartOptions {
                    parent_turn_id: Some("parent-turn".to_string()),
                    ..Default::default()
                }),
            )
            .await?,
        TurnInputSubmission::NotSubmitted {
            reason: NotSubmittedReason::ServerDraining
        },
    );
    assert!(matches!(
        child
            .start_or_steer_turn(user_message_request("delegated input").on_start(
                TurnStartOptions {
                    parent_turn_id: Some("parent-turn".to_string()),
                    ..Default::default()
                }
            ))
            .await?,
        TurnInputSubmission::Started { .. }
    ));
    wait_for_event(&child, |event| matches!(event, EventMsg::TurnComplete(_))).await;
    let request = response.single_request();
    assert!(request.body_contains_text("delegated input"));
    let metadata = responses::canonical_turn_metadata(&request.body_json())?;
    assert!(metadata.get("sampling_request_id").is_some());
    assert!(metadata.get("predecessor_response_ids").is_none());
    Ok(())
}

#[tokio::test]
async fn host_drain_allows_running_review_to_finish_its_delegate() -> anyhow::Result<()> {
    use codex_protocol::protocol::ReviewOutputEvent;
    use codex_protocol::protocol::ReviewRequest;
    use codex_protocol::protocol::ReviewTarget;

    let server = responses::start_mock_server().await;
    let expected = ReviewOutputEvent {
        overall_explanation: "review completed during drain".to_string(),
        ..Default::default()
    };
    let response = responses::mount_sse_once(
        &server,
        responses::sse(vec![
            ev_response_created("review"),
            responses::ev_assistant_message("result", &serde_json::to_string(&expected)?),
            ev_completed("review"),
        ]),
    )
    .await;
    let mut extensions = ExtensionRegistryBuilder::new();
    extensions.turn_start_admission(Arc::new(TestAdmission(
        AtomicBool::new(true),
        tokio::sync::watch::channel(()).0,
    )));
    let test = test_codex()
        .with_extensions(Arc::new(extensions.build()))
        .build_with_auto_env(&server)
        .await?;
    // The host already admitted the parent review; only its child start hits Core admission.
    test.codex
        .submit(Op::Review {
            review_request: ReviewRequest {
                target: ReviewTarget::Custom {
                    instructions: "review these changes".to_string(),
                },
                user_facing_hint: None,
            },
        })
        .await?;
    let event = wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::ExitedReviewMode(_))
    })
    .await;
    let EventMsg::ExitedReviewMode(event) = event else {
        unreachable!()
    };
    assert_eq!(event.review_output, Some(expected));
    response.single_request();
    Ok(())
}

#[tokio::test]
async fn host_drain_closes_realtime_after_handoff_error() -> anyhow::Result<()> {
    use codex_protocol::protocol::ConversationStartParams;
    use codex_protocol::protocol::RealtimeConversationClosedEvent;
    use codex_protocol::protocol::RealtimeConversationRealtimeEvent;
    use codex_protocol::protocol::RealtimeEvent;
    use codex_protocol::protocol::RealtimeHandoffRequested;
    use codex_protocol::protocol::RealtimeTranscriptEntry;

    let server = responses::start_mock_server().await;
    let response = responses::mount_sse_once(&server, responses::sse_completed("unexpected")).await;
    let realtime = responses::start_websocket_server(vec![vec![vec![
        serde_json::json!({
            "type": "session.updated",
            "session": { "id": "draining", "instructions": "backend prompt" }
        }),
        serde_json::json!({
            "type": "conversation.handoff.requested",
            "handoff_id": "rejected",
            "item_id": "rejected",
            "input_transcript": "must not start"
        }),
    ]]])
    .await;
    let mut extensions = ExtensionRegistryBuilder::new();
    extensions.turn_start_admission(Arc::new(TestAdmission(
        AtomicBool::new(true),
        tokio::sync::watch::channel(()).0,
    )));
    let test = test_codex()
        .with_extensions(Arc::new(extensions.build()))
        .with_config({
            let realtime_url = realtime.uri().to_string();
            move |config| {
                config.experimental_realtime_ws_base_url = Some(realtime_url);
                config.realtime.version = codex_config::config_toml::RealtimeWsVersion::V1;
            }
        })
        .build_with_auto_env(&server)
        .await?;
    test.codex
        .submit(Op::RealtimeConversationStart(ConversationStartParams {
            client_managed_handoffs: false,
            delegation_ack_filler: None,
            flush_transcript_tail_on_session_end: false,
            codex_responses_as_items: false,
            codex_response_item_prefix: None,
            codex_response_handoff_mode:
                codex_protocol::protocol::CodexResponseHandoffMode::Thinking,
            backend_reasoning_status: false,
            codex_response_handoff_channel_prefixes: None,
            model: None,
            output_modality: codex_protocol::protocol::RealtimeOutputModality::Audio,
            include_startup_context: false,
            initial_items: Vec::new(),
            realtime_start_instructions: None,
            realtime_end_instructions: None,
            prompt: Some(Some("backend prompt".to_string())),
            realtime_session_id: None,
            voice_session_id: None,
            transport: None,
            version: None,
        }))
        .await?;
    for expected in [
        EventMsg::RealtimeConversationRealtime(RealtimeConversationRealtimeEvent {
            payload: RealtimeEvent::HandoffRequested(RealtimeHandoffRequested {
                handoff_id: "rejected".to_string(),
                item_id: "rejected".to_string(),
                input_transcript: "must not start".to_string(),
                active_transcript: vec![RealtimeTranscriptEntry {
                    role: "user".to_string(),
                    text: "must not start".to_string(),
                }],
            }),
        }),
        EventMsg::RealtimeConversationRealtime(RealtimeConversationRealtimeEvent {
            payload: RealtimeEvent::Error(
                "Server is draining; retry the turn after reconnecting".to_string(),
            ),
        }),
        EventMsg::RealtimeConversationClosed(RealtimeConversationClosedEvent {
            reason: Some("error".to_string()),
        }),
    ] {
        let event = wait_for_event(&test.codex, |event| match event {
            EventMsg::RealtimeConversationRealtime(RealtimeConversationRealtimeEvent {
                payload: RealtimeEvent::HandoffRequested(_) | RealtimeEvent::Error(_),
            })
            | EventMsg::RealtimeConversationClosed(_) => true,
            EventMsg::TurnStarted(_) | EventMsg::Error(_) => panic!("unexpected event: {event:?}"),
            _ => false,
        })
        .await;
        assert_eq!(
            serde_json::to_value(event)?,
            serde_json::to_value(expected)?
        );
    }
    assert!(response.requests().is_empty());
    realtime.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn host_drain_allows_mailbox_work_to_start_a_turn() -> anyhow::Result<()> {
    let server = responses::start_mock_server().await;
    let response = responses::mount_sse_once(&server, responses::sse_completed("mailbox")).await;
    let mut extensions = ExtensionRegistryBuilder::new();
    extensions.turn_start_admission(Arc::new(TestAdmission(
        AtomicBool::new(true),
        tokio::sync::watch::channel(()).0,
    )));
    let test = test_codex()
        .with_extensions(Arc::new(extensions.build()))
        .build_with_auto_env(&server)
        .await?;
    // Mailbox input is memory-only and must be processed before the host exits.
    test.codex
        .submit(Op::InterAgentCommunication {
            communication: InterAgentCommunication::new(
                AgentPath::try_from("/root/worker").expect("valid agent path"),
                AgentPath::root(),
                Vec::new(),
                "mail while draining".to_string(),
                /*trigger_turn*/ true,
            ),
            start_options: Default::default(),
        })
        .await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    assert!(
        response
            .single_request()
            .body_contains_text("mail while draining")
    );
    Ok(())
}

fn user_message_request(text: &str) -> TurnInputRequest {
    TurnInputRequest::user_input(vec![UserInput::Text {
        text: text.to_string(),
        text_elements: Vec::new(),
    }])
}

async fn submit_user_message(
    codex: &codex_core::CodexThread,
    text: &str,
) -> codex_protocol::error::Result<TurnInputSubmission> {
    codex.start_or_steer_turn(user_message_request(text)).await
}

#[test_case(ModeKind::Default, ModeKind::Plan; "automatic input cannot enter Plan")]
#[test_case(ModeKind::Plan, ModeKind::Default; "automatic input cannot leave Plan")]
#[tokio::test]
async fn start_turn_if_idle_keeps_automatic_plan_rejections_atomic(
    current_mode: ModeKind,
    proposed_mode: ModeKind,
) {
    let server = responses::start_mock_server().await;
    let test = test_codex()
        .build_with_auto_env(&server)
        .await
        .expect("build turn-input submission session");
    let mut collaboration_mode = test.codex.config_snapshot().await.collaboration_mode;
    collaboration_mode.mode = current_mode;
    submit_thread_settings(
        &test.codex,
        ThreadSettingsOverrides {
            collaboration_mode: Some(collaboration_mode.clone()),
            ..Default::default()
        },
    )
    .await
    .expect("set the current collaboration mode");
    let current_settings = test.codex.thread_settings_snapshot().await;
    collaboration_mode.mode = proposed_mode;
    let overrides = ThreadSettingsOverrides {
        collaboration_mode: Some(collaboration_mode.clone()),
        ..Default::default()
    };
    let submission = test
        .codex
        .start_turn_if_idle(
            TurnInputRequest::new(TurnInput::ResponseItem(responses::user_message_item(
                "rejected automatic input",
            )))
            .with_thread_settings(overrides.clone()),
        )
        .await
        .expect("automatic Plan admission should return a typed rejection");
    assert_eq!(
        submission,
        StartIfIdleSubmission::NotSubmitted {
            reason: NotSubmittedReason::PlanMode,
        }
    );
    assert_eq!(
        test.codex.thread_settings_snapshot().await,
        current_settings
    );

    // Rejection releases the idle reservation, and an explicit user can make
    // either transition without receiving the rejected automatic input.
    let response_mock = responses::mount_sse_once(
        &server,
        responses::sse(vec![ev_response_created("resp-1"), ev_completed("resp-1")]),
    )
    .await;
    let started = test
        .codex
        .start_turn_if_idle(
            user_message_request("explicit user input").with_thread_settings(overrides),
        )
        .await
        .expect("rejection must release the idle reservation for explicit user input");
    assert!(matches!(started, StartIfIdleSubmission::Started { .. }));
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    assert_eq!(
        test.codex.config_snapshot().await.collaboration_mode,
        collaboration_mode
    );
    let request = response_mock.single_request();
    assert!(request.body_contains_text("explicit user input"));
    assert!(!request.body_contains_text("rejected automatic input"));
}

#[tokio::test]
async fn recover_turn_if_idle_preserves_id_and_resumes_plan_mode() {
    let server = responses::start_mock_server().await;
    let response_mock =
        responses::mount_sse_once(&server, responses::sse_completed("resp-1")).await;
    let test = test_codex()
        .build_with_auto_env(&server)
        .await
        .expect("build recovered turn session");
    let turn_id = "durable-recovered-turn";

    let submission = test
        .codex
        .recover_turn_if_idle(RecoverTurnRequest {
            turn_id: turn_id.to_string(),
            thread_settings: ThreadSettingsOverrides {
                collaboration_mode: Some(CollaborationMode {
                    mode: ModeKind::Plan,
                    settings: Settings {
                        model: test.session_configured.model.clone(),
                        reasoning_effort: None,
                        developer_instructions: None,
                    },
                }),
                ..Default::default()
            },
            trace: None,
            prompt_cache_ttl: None,
            cyber_access_program: None,
        })
        .await
        .expect("recovered turn should start");
    assert_eq!(
        submission,
        StartIfIdleSubmission::Started {
            user_item_uuid: None,
            root_turn_id: turn_id.to_string(),
            turn_id: turn_id.to_string()
        }
    );
    assert_eq!(
        test.codex.config_snapshot().await.collaboration_mode.mode,
        ModeKind::Plan
    );

    let started = wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnStarted(_))
    })
    .await;
    let EventMsg::TurnStarted(started) = started else {
        unreachable!("wait_for_event returned unexpected event");
    };
    assert_eq!(started.turn_id, turn_id);
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;

    let request = response_mock.single_request();
    let turn_metadata: Value = serde_json::from_str(
        request
            .header("x-codex-turn-metadata")
            .as_deref()
            .expect("recovered turn should include turn metadata"),
    )
    .expect("recovered turn metadata should be valid JSON");
    assert_eq!(
        (
            turn_metadata.get("turn_trigger"),
            turn_metadata.get("parent_turn_id"),
            turn_metadata["root_turn_id"].as_str(),
        ),
        (None, None, Some(turn_id))
    );
    let user_input_groups = request.message_input_text_groups("user");
    assert_eq!(user_input_groups.len(), 1);
    assert_eq!(user_input_groups[0].len(), 1);
    assert!(user_input_groups[0][0].starts_with("<environment_context>"));
}

#[derive(Default)]
pub(super) struct RecoveryLifecycleBarrier {
    pub(super) block_next: AtomicBool,
    pub(super) entered: tokio::sync::Notify,
    block_stop: AtomicBool,
    stop_entered: tokio::sync::Notify,
    release_stop: tokio::sync::Notify,
}

impl codex_extension_api::TurnLifecycleContributor for RecoveryLifecycleBarrier {
    fn turn_start_phase(
        &self,
        _thread_store: &codex_extension_api::ExtensionData,
    ) -> codex_extension_api::TurnStartPhase {
        codex_extension_api::TurnStartPhase::RegularTaskStart
    }

    fn on_turn_start<'a>(
        &'a self,
        _input: codex_extension_api::TurnStartInput<'a>,
    ) -> codex_extension_api::ExtensionFuture<'a, ()> {
        Box::pin(async move {
            if self.block_next.swap(false, Ordering::SeqCst) {
                self.entered.notify_one();
                std::future::pending::<()>().await;
            }
        })
    }

    fn on_turn_stop<'a>(
        &'a self,
        _input: codex_extension_api::TurnStopInput<'a>,
    ) -> codex_extension_api::ExtensionFuture<'a, ()> {
        Box::pin(async move {
            if self.block_stop.swap(false, Ordering::SeqCst) {
                self.stop_entered.notify_one();
                self.release_stop.notified().await;
            }
        })
    }
}

enum RecoveryPause {
    AfterContext,
    BeforeContext,
    AfterLateCompletion,
    LegacyRollout,
}

/// Cold recovery preserves attribution across repeated restarts, leaves unknown
/// triggers absent, and starts new turns with fresh attribution.
#[test_case(Some("automation"), RecoveryPause::AfterContext; "automation")]
#[test_case(None, RecoveryPause::AfterContext; "unknown_trigger")]
#[test_case(None, RecoveryPause::LegacyRollout; "legacy_root")]
#[test_case(Some("automation"), RecoveryPause::BeforeContext; "before_context_is_written")]
#[test_case(Some("composer"), RecoveryPause::AfterLateCompletion; "after_previous_turn_completes_late")]
#[tokio::test]
async fn recovery_preserves_durable_turn_attribution(
    trigger: Option<&str>,
    pause: RecoveryPause,
) -> anyhow::Result<()> {
    let mut server = responses::start_mock_server().await;
    responses::mount_sse_once(&server, responses::sse_completed("prior-user-turn")).await;
    let barrier = Arc::new(RecoveryLifecycleBarrier::default());
    let mut extensions = ExtensionRegistryBuilder::new();
    extensions.turn_lifecycle_contributor(barrier.clone());
    let mut builder = test_codex()
        .with_extensions(Arc::new(extensions.build()))
        .with_config(|config| config.model_provider.include_internal_metadata = true);
    let mut test = builder.build_with_auto_env(&server).await?;
    barrier.block_stop.store(
        matches!(pause, RecoveryPause::AfterLateCompletion),
        Ordering::SeqCst,
    );
    let TurnInputSubmission::Started {
        turn_id: previous_turn_id,
        ..
    } = submit_user_message(&test.codex, "establish the initial context baseline").await?
    else {
        panic!("expected the initial turn");
    };
    if matches!(pause, RecoveryPause::AfterLateCompletion) {
        timeout(
            Duration::from_secs(/*secs*/ 10),
            barrier.stop_entered.notified(),
        )
        .await?;
    } else {
        wait_for_event(&test.codex, |event| {
            matches!(event, EventMsg::TurnComplete(event) if event.turn_id == previous_turn_id)
        })
        .await;
    }
    let initial = if matches!(pause, RecoveryPause::BeforeContext) {
        barrier.block_next.store(true, Ordering::SeqCst);
        None
    } else {
        Some(
            responses::mount_response_once(
                &server,
                responses::sse_response(responses::sse_completed("initial"))
                    .set_delay(Duration::from_secs(/*secs*/ 60)),
            )
            .await,
        )
    };
    let parent = trigger.map(|_| "parent-turn");
    let initiating_agent_path =
        parent.map(|_| AgentPath::root().join("requester").expect("requester path"));
    let root = "root-turn";
    let client_turn_id = (!matches!(pause, RecoveryPause::LegacyRollout)).then_some("caller-turn");
    let request = if trigger == Some("automation") {
        TurnInputRequest::user_input(Vec::new())
    } else {
        user_message_request("recover this work")
    };
    let request = request.on_start(TurnStartOptions {
        client_turn_id: client_turn_id.map(str::to_owned),
        turn_trigger: trigger.map(str::to_owned),
        parent_turn_id: parent.map(str::to_owned),
        root_turn_id: Some(root.to_owned()),
        initiating_agent_path: initiating_agent_path.clone(),
        ..Default::default()
    });
    let turn_id = if matches!(pause, RecoveryPause::AfterLateCompletion) {
        let TurnInputSubmission::Started { turn_id, .. } =
            test.codex.start_or_steer_turn(request).await?
        else {
            panic!("expected a new turn while the previous stop hook is pending");
        };
        turn_id
    } else {
        let StartIfIdleSubmission::Started { turn_id, .. } =
            test.codex.start_turn_if_idle(request).await?
        else {
            panic!("expected a new turn");
        };
        turn_id
    };
    timeout(Duration::from_secs(/*secs*/ 10), async {
        if let Some(initial) = initial {
            initial.wait_for_request(/*index*/ 0).await;
        } else {
            barrier.entered.notified().await;
        }
    })
    .await?;
    if matches!(pause, RecoveryPause::AfterLateCompletion) {
        barrier.release_stop.notify_one();
        wait_for_event(&test.codex, |event| {
            matches!(event, EventMsg::TurnComplete(event) if event.turn_id == previous_turn_id)
        })
        .await;
    }
    let thread_settings = test.codex.restorable_thread_settings().await;
    if let Some(url) = test.executor_environment().exec_server_url() {
        builder = builder.with_exec_server_url(url);
    }

    for attempt in 0..2 {
        assert_eq!(
            test.codex.suspend_turn_and_shutdown().await?,
            codex_core::SuspendTurnOutcome::Suspended {
                turn_id: turn_id.clone()
            },
        );
        let rollout_path = test.codex.rollout_path().expect("durable rollout");
        test.thread_manager
            .remove_thread(&test.session_configured.thread_id)
            .await
            .expect("suspended thread is loaded");
        if attempt == 0 && matches!(pause, RecoveryPause::LegacyRollout) {
            let mut legacy_rollout = String::new();
            for line in std::fs::read_to_string(&rollout_path)?.lines() {
                let mut item: Value = serde_json::from_str(line)?;
                if let Some(payload) = item["payload"].as_object_mut() {
                    payload.remove("turn_attribution");
                }
                legacy_rollout.push_str(&serde_json::to_string(&item)?);
                legacy_rollout.push('\n');
            }
            std::fs::write(&rollout_path, legacy_rollout)?;
        }
        server = responses::start_mock_server().await;
        let response = responses::mount_response_once(
            &server,
            responses::sse_response(responses::sse_completed("recovered"))
                .set_delay(Duration::from_secs(/*secs*/ 60)),
        )
        .await;
        test = builder
            .resume(&server, Arc::clone(&test.home), rollout_path)
            .await?;
        assert_eq!(
            test.codex
                .recover_turn_if_idle(RecoverTurnRequest {
                    turn_id: turn_id.clone(),
                    thread_settings: ThreadSettingsOverrides {
                        environments: thread_settings.environments.clone(),
                        ..Default::default()
                    },
                    trace: None,
                    prompt_cache_ttl: None,
                    cyber_access_program: None,
                })
                .await?,
            StartIfIdleSubmission::Started {
                user_item_uuid: None,
                root_turn_id: root.to_owned(),
                turn_id: turn_id.clone()
            },
        );
        let started = wait_for_event_match(&test.codex, |event| match event {
            EventMsg::TurnStarted(event) if event.turn_id == turn_id => Some(event.clone()),
            _ => None,
        })
        .await;
        assert_eq!(started.client_turn_id.as_deref(), client_turn_id);
        assert_eq!(
            started.turn_attribution,
            Some(TurnAttribution {
                turn_id: turn_id.clone(),
                client_turn_id: client_turn_id.map(str::to_owned),
                turn_trigger: trigger.map(str::to_owned),
                parent_turn_id: parent.map(str::to_owned),
                root_turn_id: Some(root.to_owned()),
                initiating_agent_path: initiating_agent_path.clone(),
            }),
        );
        let request = timeout(
            Duration::from_secs(/*secs*/ 10),
            response.wait_for_request(/*index*/ 0),
        )
        .await?;
        responses::assert_predecessors(&request.body_json(), /*expected*/ None)?;
        let metadata: Value = serde_json::from_str(
            &request
                .header("x-codex-turn-metadata")
                .expect("turn metadata"),
        )?;
        assert_eq!(metadata.get("client_turn_id"), None);
        assert_eq!(
            (
                metadata["turn_id"].as_str(),
                metadata["turn_trigger"].as_str(),
                metadata["parent_turn_id"].as_str(),
                metadata["root_turn_id"].as_str(),
            ),
            (Some(turn_id.as_str()), trigger, parent, Some(root)),
            "recovery attempt {attempt}",
        );
    }
    test.codex.submit(Op::Interrupt).await?;
    let aborted = wait_for_event_match(&test.codex, |event| match event {
        EventMsg::TurnAborted(event) => Some(event.clone()),
        _ => None,
    })
    .await;
    assert_eq!(
        (
            aborted.turn_id.as_deref(),
            aborted.root_turn_id.as_deref(),
            aborted.client_turn_id.as_deref(),
        ),
        (Some(turn_id.as_str()), Some(root), client_turn_id),
    );
    if trigger != Some("automation") {
        return Ok(());
    }
    let next_server = responses::start_mock_server().await;
    test = builder.restart(&next_server, &test).await?;
    test.codex.restore_thread_settings(thread_settings).await?;
    let response = responses::mount_sse_once(&next_server, responses::sse_completed("new")).await;
    let TurnInputSubmission::Started {
        turn_id: next_turn_id,
        ..
    } = test
        .codex
        .start_or_steer_turn(
            user_message_request("new human work").on_start(TurnStartOptions {
                turn_trigger: Some("composer".to_owned()),
                ..Default::default()
            }),
        )
        .await?
    else {
        panic!("expected a new turn");
    };
    let next_attribution = wait_for_event_match(&test.codex, |event| match event {
        EventMsg::TurnStarted(event) if event.turn_id == next_turn_id => {
            event.turn_attribution.clone()
        }
        _ => None,
    })
    .await;
    assert_eq!(next_attribution.client_turn_id, None);
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    let request = response.single_request();
    let metadata: Value = serde_json::from_str(
        &request
            .header("x-codex-turn-metadata")
            .expect("turn metadata"),
    )?;
    assert_eq!(
        (
            metadata["turn_trigger"].as_str(),
            metadata.get("parent_turn_id"),
            metadata["root_turn_id"].as_str()
        ),
        (Some("composer"), None, Some(next_turn_id.as_str())),
    );
    Ok(())
}

/// Internal continuation creates a new turn without adding user authorization.
#[tokio::test]
async fn continue_turn_if_idle_starts_new_turn_with_internal_input() {
    let server = responses::start_mock_server().await;
    let mut extensions = ExtensionRegistryBuilder::new();
    extensions.thread_lifecycle_contributor(Arc::new(ThreadIdle));
    let test = test_codex()
        .with_model("gpt-5.6-sol")
        .with_extensions(Arc::new(extensions.build()))
        .with_config(|config| {
            config.model_provider.include_internal_metadata = true;
            config
                .features
                .enable(codex_features::Feature::FastMode)
                .unwrap();
        })
        .build_with_auto_env(&server)
        .await
        .unwrap();
    responses::mount_sse_once(&server, responses::sse_completed("original")).await;
    let TurnInputSubmission::Started {
        turn_id: previous_turn_id,
        ..
    } = test
        .codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "Do the work".to_string(),
            text_elements: Vec::new(),
        }]))
        .await
        .unwrap()
    else {
        panic!("original turn did not start")
    };
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    ThreadIdle::wait(&test.codex).await;
    let mock = responses::mount_sse_once(&server, responses::sse_completed("continued")).await;
    let input = ContextualUserFragment::into(InternalModelContextFragment::new(
        InternalContextSource::from_static("daemon_recovery"),
        "Continue the interrupted work.",
    ));
    let schema = serde_json::json!({"type":"object","properties":{},"additionalProperties":false});
    let submission = test
        .codex
        .continue_turn_if_idle(
            TurnInputRequest::new(TurnInput::ResponseItem(input.clone()))
                .with_additional_context(BTreeMap::from([(
                    "recovery_info".to_string(),
                    AdditionalContextEntry::new(
                        "active tab".to_string(),
                        AdditionalContextKind::Untrusted,
                    ),
                )]))
                .on_start(TurnStartOptions {
                    client_turn_id: Some("caller-turn".to_string()),
                    final_output_json_schema: Some(schema.clone()),
                    service_tier: Some("priority".to_string()),
                    root_turn_id: Some("originating-turn".to_string()),
                    ..Default::default()
                }),
            previous_turn_id.clone(),
        )
        .await
        .unwrap();
    let TurnInputSubmission::Started { turn_id, .. } = submission else {
        panic!("continuation did not start")
    };
    let mut saw_start = false;
    wait_for_event(&test.codex, |event| {
        if let EventMsg::TurnStarted(event) = event
            && event.turn_id == turn_id
        {
            saw_start = true;
            assert_eq!(
                event
                    .turn_attribution
                    .as_ref()
                    .expect("regular turn attribution")
                    .client_turn_id,
                None,
            );
        }
        assert!(!matches!(event, EventMsg::UserMessage(_)));
        assert!(!matches!(event, EventMsg::ItemCompleted(event)
            if matches!(event.item, codex_protocol::items::TurnItem::UserMessage(_))));
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    assert!(saw_start);
    ThreadIdle::wait(&test.codex).await;
    let request = mock.single_request();
    assert!(request.has_content_kinds(&["daemon_recovery.internal_context"]));
    assert!(
        request
            .inputs_of_type("function_call_output")
            .iter()
            .any(|item| item["name"] == "recovery_info" && item["output"] == "active tab")
    );
    let metadata: Value = serde_json::from_str(
        &request
            .header("x-codex-turn-metadata")
            .expect("turn metadata"),
    )
    .unwrap();
    assert_eq!(metadata["root_turn_id"], "originating-turn");
    let body = request.body_json();
    responses::assert_predecessors(&body, Some(&[])).unwrap();
    assert_eq!(body["text"]["format"]["schema"], schema);
    assert_eq!(body["service_tier"], "priority");
    // The continuation has completed, but the saved previous ID is still stale.
    assert_eq!(
        test.codex
            .continue_turn_if_idle(
                TurnInputRequest::new(TurnInput::ResponseItem(ContextualUserFragment::into(
                    InternalModelContextFragment::new(
                        InternalContextSource::from_static("daemon_recovery"),
                        "Continue."
                    ),
                ))),
                previous_turn_id,
            )
            .await
            .unwrap(),
        TurnInputSubmission::NotSubmitted {
            reason: NotSubmittedReason::Superseded
        }
    );
    assert_eq!(mock.requests().len(), 1);
    submit_thread_settings(
        &test.codex,
        ThreadSettingsOverrides {
            approval_policy: Some(AskForApproval::OnRequest),
            ..Default::default()
        },
    )
    .await
    .expect("update permissions before continuation admission");
    assert_eq!(
        test.codex
            .continue_turn_if_idle(
                TurnInputRequest::new(TurnInput::ResponseItem(input)),
                turn_id,
            )
            .await
            .unwrap(),
        TurnInputSubmission::NotSubmitted {
            reason: NotSubmittedReason::Superseded
        }
    );
    assert_eq!(mock.requests().len(), 1);
}

struct CompletedInputRecorder(mpsc::UnboundedSender<(String, String, Option<Value>)>);

impl TurnLifecycleContributor for CompletedInputRecorder {
    fn on_item_completed_with_metadata<'a>(
        &'a self,
        _thread_store: &'a ExtensionData,
        turn_store: &'a ExtensionData,
        item: &'a TurnItem,
        data: Option<&'a BTreeMap<String, Value>>,
    ) -> ExtensionFuture<'a, ()> {
        Box::pin(async move {
            if let TurnItem::UserMessage(message) = item {
                self.0
                    .send((
                        turn_store.level_id().to_owned(),
                        message.message(),
                        data.and_then(|data| data.get("test")).cloned(),
                    ))
                    .expect("completion receiver");
            }
        })
    }
}

/// Concurrent submissions can reuse a client ID. Both completions must carry their own
/// metadata to the accepting turn, whichever message wins the race to start it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turn_input_submission_reports_started_and_steered_for_concurrent_submissions() {
    let (release_response, response_gate) = oneshot::channel();
    let (server, _completions) = start_streaming_sse_server(vec![
        vec![
            StreamingSseChunk {
                gate: None,
                body: responses::sse(vec![ev_response_created("resp-1")]),
            },
            StreamingSseChunk {
                gate: Some(response_gate),
                body: responses::sse(vec![ev_completed("resp-1")]),
            },
        ],
        vec![StreamingSseChunk {
            gate: None,
            body: responses::sse(vec![ev_response_created("resp-2"), ev_completed("resp-2")]),
        }],
    ])
    .await;
    let (tx, mut completions) = mpsc::unbounded_channel();
    let mut extensions = ExtensionRegistryBuilder::new();
    extensions.turn_lifecycle_contributor(Arc::new(CompletedInputRecorder(tx)));
    let test = test_codex()
        .with_extensions(Arc::new(extensions.build()))
        .with_model("gpt-5.4")
        .build_with_streaming_server(&server)
        .await
        .expect("build turn-input submission session");
    let codex = Arc::clone(&test.codex);
    let barrier = Arc::new(Barrier::new(3));

    let annotated = |text: &str| {
        let mut request = TurnInputRequest::new(TurnInput::UserInput {
            content: vec![UserInput::Text {
                text: text.to_owned(),
                text_elements: Vec::new(),
            }],
            client_id: Some("shared-id".to_owned()),
        });
        request.user_input_extension_data.insert(
            "test".into(),
            Value::from(format!("extension-test-marker:{text}")),
        );
        request.on_start(TurnStartOptions {
            client_turn_id: Some(format!("caller-turn:{text}")),
            ..Default::default()
        })
    };
    let first_submission = tokio::spawn({
        let codex = Arc::clone(&codex);
        let barrier = Arc::clone(&barrier);
        async move {
            barrier.wait().await;
            codex.start_or_steer_turn(annotated("first message")).await
        }
    });
    let second_submission = tokio::spawn({
        let codex = Arc::clone(&codex);
        let barrier = Arc::clone(&barrier);
        async move {
            barrier.wait().await;
            codex.start_or_steer_turn(annotated("second message")).await
        }
    });
    barrier.wait().await;

    timeout(
        Duration::from_secs(5),
        server.wait_for_request_count(/*count*/ 1),
    )
    .await
    .expect("the started turn should reach its first model request");
    release_response
        .send(())
        .expect("response gate should remain open");

    let (first_submission, second_submission) = timeout(Duration::from_secs(5), async {
        tokio::join!(first_submission, second_submission)
    })
    .await
    .expect("both concurrent submissions should resolve once their messages are submitted");
    let first_submission = first_submission
        .expect("first submission task should finish")
        .expect("first user message should be submitted");
    let second_submission = second_submission
        .expect("second submission task should finish")
        .expect("second user message should be submitted");
    let (started_turn_id, steered_turn_id, started_message) =
        match (&first_submission, &second_submission) {
            (
                TurnInputSubmission::Started {
                    turn_id: started, ..
                },
                TurnInputSubmission::Steered {
                    turn_id: steered, ..
                },
            ) => (started, steered, "first message"),
            (
                TurnInputSubmission::Steered {
                    turn_id: steered, ..
                },
                TurnInputSubmission::Started {
                    turn_id: started, ..
                },
            ) => (started, steered, "second message"),
            _ => panic!(
                "concurrent messages must start exactly one turn and steer the other: \
             {first_submission:?}, {second_submission:?}"
            ),
        };
    assert_eq!(started_turn_id, steered_turn_id);

    let attribution = wait_for_event_match(codex.as_ref(), |event| match event {
        EventMsg::TurnStarted(event) if &event.turn_id == started_turn_id => {
            event.turn_attribution.clone()
        }
        _ => None,
    })
    .await;
    let completed_client_turn_id = wait_for_event_match(codex.as_ref(), |event| match event {
        EventMsg::TurnComplete(event) if &event.turn_id == started_turn_id => {
            Some(event.client_turn_id.clone())
        }
        _ => None,
    })
    .await;
    let client_turn_id = format!("caller-turn:{started_message}");
    assert_eq!(
        attribution.client_turn_id.as_deref(),
        Some(client_turn_id.as_str())
    );
    assert_eq!(completed_client_turn_id, Some(client_turn_id));

    let requests = server.requests().await;
    assert_eq!(requests.len(), 2);
    let request_bodies: Vec<Value> = requests
        .iter()
        .map(|request| serde_json::from_slice(request).expect("parse model request"))
        .collect();
    assert!(request_bodies[0].to_string().contains(started_message));
    assert!(request_bodies[1].to_string().contains("first message"));
    assert!(request_bodies[1].to_string().contains("second message"));

    let mut recorded = [
        completions.try_recv().unwrap(),
        completions.try_recv().unwrap(),
    ];
    recorded.sort_by(|a, b| a.1.cmp(&b.1));
    for ((turn, message, data), expected) in recorded
        .into_iter()
        .zip(["first message", "second message"])
    {
        assert_eq!(&turn, started_turn_id);
        assert_eq!(message, expected);
        assert_eq!(
            data,
            Some(Value::from(format!("extension-test-marker:{expected}")))
        );
    }
    assert!(
        request_bodies
            .iter()
            .all(|body| !body.to_string().contains("extension-test-marker:"))
    );

    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turn_input_submission_applies_thread_settings_only_after_accepted_input() {
    let (release_response, response_gate) = oneshot::channel();
    let (server, _completions) = start_streaming_sse_server(vec![
        vec![
            StreamingSseChunk {
                gate: None,
                body: responses::sse(vec![ev_response_created("resp-1")]),
            },
            StreamingSseChunk {
                gate: Some(response_gate),
                body: responses::sse(vec![ev_completed("resp-1")]),
            },
        ],
        vec![StreamingSseChunk {
            gate: None,
            body: responses::sse(vec![ev_response_created("resp-2"), ev_completed("resp-2")]),
        }],
    ])
    .await;
    let test = test_codex()
        .with_model("gpt-5.4")
        .with_config(|config| {
            config.permissions.approval_policy = Constrained::allow_any(AskForApproval::OnRequest);
        })
        .build_with_streaming_server(&server)
        .await
        .expect("build approval-constrained turn-input submission session");
    let codex = &test.codex;

    let started = submit_user_message(codex, "start turn")
        .await
        .expect("first message should start a turn");
    let TurnInputSubmission::Started { turn_id, .. } = started else {
        panic!("first message should start a turn");
    };
    timeout(
        Duration::from_secs(5),
        server.wait_for_request_count(/*count*/ 1),
    )
    .await
    .expect("started turn should reach its first model request");

    let steered_cwd = test.config.cwd.join("steered-environment");
    let steered_environments =
        TurnEnvironmentSelections::new(steered_cwd.clone(), vec![local(steered_cwd)]);
    let steered = codex
        .start_or_steer_turn(
            user_message_request("steer active turn").with_thread_settings(
                ThreadSettingsOverrides {
                    approval_policy: Some(AskForApproval::Never),
                    environments: Some(steered_environments.clone().into_requests()),
                    ..Default::default()
                },
            ),
        )
        .await
        .expect("persistent settings should not reject a steer");
    assert_matches!(
        steered,
        TurnInputSubmission::Steered { turn_id: actual, root_turn_id: root, user_item_uuid: Some(_) }
            if actual == turn_id && root == turn_id
    );
    assert_eq!(
        codex.config_snapshot().await.approval_policy,
        AskForApproval::Never
    );
    assert_eq!(
        codex.environment_selections().await,
        steered_environments.environments
    );

    release_response
        .send(())
        .expect("response gate should remain open");
    wait_for_event(codex, |event| matches!(event, EventMsg::TurnComplete(_))).await;

    let rejected_cwd = test.config.cwd.join("rejected-environment");
    let rejected = codex
        .steer_turn(
            user_message_request("no active turn").with_thread_settings(ThreadSettingsOverrides {
                approval_policy: Some(AskForApproval::OnRequest),
                environments: Some(TurnEnvironmentRequests::new(
                    rejected_cwd.clone(),
                    vec![local_request(rejected_cwd)],
                )),
                ..Default::default()
            }),
            "missing-turn".to_string(),
        )
        .await
        .expect("idle steer should return a typed rejection");
    assert_eq!(
        rejected,
        SteerSubmission::NotSubmitted {
            reason: NotSubmittedReason::NoActiveTurn,
        }
    );
    assert_eq!(
        codex.config_snapshot().await.approval_policy,
        AskForApproval::Never
    );
    assert_eq!(
        codex.environment_selections().await,
        steered_environments.environments
    );
    server.shutdown().await;
}

#[tokio::test]
async fn start_or_steer_turn_requires_matching_active_output_schema() {
    let (release_response, response_gate) = oneshot::channel();
    let (server, _completions) = start_streaming_sse_server(vec![
        vec![
            StreamingSseChunk {
                gate: None,
                body: responses::sse(vec![ev_response_created("resp-1")]),
            },
            StreamingSseChunk {
                gate: Some(response_gate),
                body: responses::sse(vec![ev_completed("resp-1")]),
            },
        ],
        vec![StreamingSseChunk {
            gate: None,
            body: responses::sse(vec![ev_response_created("resp-2"), ev_completed("resp-2")]),
        }],
    ])
    .await;
    let test = test_codex()
        .with_config(|config| {
            config.permissions.approval_policy = Constrained::allow_any(AskForApproval::OnRequest);
        })
        .build_with_streaming_server(&server)
        .await
        .expect("build turn-input submission session");
    let codex = &test.codex;
    let active_schema: Value = serde_json::from_str(
        r#"{"type":"object","properties":{"answer":{"type":"string"},"count":{"type":"number"}},"required":["answer","count"]}"#,
    )
    .expect("parse active schema");
    let matching_schema_with_different_object_order: Value = serde_json::from_str(
        r#"{"required":["answer","count"],"properties":{"count":{"type":"number"},"answer":{"type":"string"}},"type":"object"}"#,
    )
    .expect("parse matching schema");
    let different_schema: Value = serde_json::from_str(
        r#"{"type":"object","properties":{"answer":{"type":"number"}},"required":["answer"]}"#,
    )
    .expect("parse different schema");

    let started = codex
        .start_or_steer_turn(
            user_message_request("start turn").on_start(TurnStartOptions {
                final_output_json_schema: Some(active_schema),
                ..Default::default()
            }),
        )
        .await
        .expect("first message should start a turn");
    let TurnInputSubmission::Started { turn_id, .. } = started else {
        panic!("first message should start a turn");
    };
    timeout(
        Duration::from_secs(5),
        server.wait_for_request_count(/*count*/ 1),
    )
    .await
    .expect("started turn should reach its first model request");

    let rejected = codex
        .start_or_steer_turn(
            user_message_request("rejected steer")
                .with_thread_settings(ThreadSettingsOverrides {
                    approval_policy: Some(AskForApproval::Never),
                    ..Default::default()
                })
                .on_start(TurnStartOptions {
                    final_output_json_schema: Some(different_schema),
                    ..Default::default()
                }),
        )
        .await
        .expect("schema mismatch should return a typed rejection");
    assert_eq!(
        rejected,
        TurnInputSubmission::NotSubmitted {
            reason: NotSubmittedReason::ActiveTurnOutputSchemaMismatch,
        }
    );
    assert_eq!(
        codex.config_snapshot().await.approval_policy,
        AskForApproval::OnRequest
    );

    let steered = codex
        .start_or_steer_turn(
            user_message_request("accepted steer").on_start(TurnStartOptions {
                final_output_json_schema: Some(matching_schema_with_different_object_order),
                ..Default::default()
            }),
        )
        .await
        .expect("matching schema should steer");
    assert_matches!(
        steered,
        TurnInputSubmission::Steered { turn_id: actual, root_turn_id: root, user_item_uuid: Some(_) }
            if actual == turn_id && root == turn_id
    );

    release_response
        .send(())
        .expect("response gate should remain open");
    wait_for_event(codex, |event| matches!(event, EventMsg::TurnComplete(_))).await;

    let requests = server.requests().await;
    assert_eq!(requests.len(), 2);
    let second_request = String::from_utf8_lossy(&requests[1]);
    assert!(second_request.contains("accepted steer"));
    assert!(!second_request.contains("rejected steer"));
    server.shutdown().await;
}

#[test_case(Vec::new(), "local"; "automatic")]
#[test_case(vec![UserInput::Text { text: "Do the work".into(), text_elements: Vec::new() }], "local"; "user")]
#[cfg_attr(unix, test_case(Vec::new(), "remote"; "remote_stays_idle"))]
#[tokio::test]
async fn sampling_is_ready_for_daemon_recovery(
    input: Vec<UserInput>,
    executor: &str,
) -> anyhow::Result<()> {
    let (release, gate) = oneshot::channel();
    let (server, _completions) = start_streaming_sse_server(vec![vec![StreamingSseChunk {
        gate: Some(gate),
        body: responses::sse_completed("automatic"),
    }]])
    .await;
    #[cfg(unix)]
    let remote = if executor == "remote" {
        Some(core_test_support::exec_server::ExecServerProcess::start().await?)
    } else {
        None
    };
    let mut builder = test_codex();
    #[cfg(unix)]
    if let Some(remote) = &remote {
        builder = builder.with_exec_server_url(&remote.websocket_url);
    }
    let test = builder.build_with_streaming_server(&server).await?;
    let client_turn_id = "caller:daemon-turn/01";
    let StartIfIdleSubmission::Started { turn_id, .. } = test
        .codex
        .start_turn_if_idle(
            TurnInputRequest::user_input(input).on_start(TurnStartOptions {
                client_turn_id: Some(client_turn_id.to_owned()),
                ..Default::default()
            }),
        )
        .await?
    else {
        panic!("sampling should start");
    };
    timeout(
        Duration::from_secs(5),
        server.wait_for_request_count(/*count*/ 1),
    )
    .await?;
    let active = test.codex.interrupted_turn().await;
    assert_eq!(
        active.map(|(id, options, _)| (id, options.client_turn_id)),
        (executor == "local").then_some((turn_id, Some(client_turn_id.to_owned())))
    );
    release.send(()).expect("sampling is waiting");
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn daemon_recovery_includes_local_environment_that_finished_starting() -> anyhow::Result<()> {
    let (release, gate) = oneshot::channel();
    let (server, _completions) = start_streaming_sse_server(vec![
        vec![StreamingSseChunk {
            gate: None,
            body: responses::sse(vec![
                ev_response_created("wait"),
                responses::ev_function_call(
                    "wait-local",
                    "wait_for_environment",
                    r#"{"environment_id":"local"}"#,
                ),
                ev_completed("wait"),
            ]),
        }],
        vec![StreamingSseChunk {
            gate: Some(gate),
            body: responses::sse_completed("done"),
        }],
    ])
    .await;
    let test = test_codex()
        .with_config(|config| {
            config.features.enable(Feature::DeferredExecutor).unwrap();
        })
        .build_with_streaming_server(&server)
        .await?;
    let cwd = test.config.cwd.join("new-workspace");
    std::fs::create_dir(&cwd)?;
    let selection = local(cwd.clone());
    // A different workspace starts a new attachment. On this single-threaded runtime,
    // turn startup captures it before the spawned setup task can run.
    let started = test
        .codex
        .start_turn_if_idle(
            user_message_request("wait for the environment").with_thread_settings(
                ThreadSettingsOverrides {
                    environments: Some(TurnEnvironmentRequests::new(
                        cwd,
                        vec![selection.clone().into_request()],
                    )),
                    ..Default::default()
                },
            ),
        )
        .await?;
    let StartIfIdleSubmission::Started { turn_id, .. } = started else {
        anyhow::bail!("turn should start");
    };

    timeout(
        Duration::from_secs(5),
        server.wait_for_request_count(/*count*/ 2),
    )
    .await?;
    let request: Value = serde_json::from_slice(&server.requests().await[1])?;
    let output = request["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["type"] == "function_call_output" && item["call_id"] == "wait-local")
        .expect("the second request should contain the wait result");
    assert_eq!(
        serde_json::from_str::<Value>(output["output"].as_str().unwrap())?,
        serde_json::json!({"environment_id": "local", "status": "ready"}),
    );
    assert_eq!(
        test.codex
            .interrupted_turn()
            .await
            .map(|(id, _, environment)| (id, environment)),
        Some((turn_id, selection)),
    );
    release.send(()).expect("the model response is waiting");
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    Ok(())
}

/// Retention and output kind follow each output through submission, steering, and storage.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tool_output_retention_is_submission_metadata() -> anyhow::Result<()> {
    let (release, gate) = oneshot::channel();
    let (server, _completions) = start_streaming_sse_server(vec![
        vec![StreamingSseChunk {
            gate: Some(gate),
            body: responses::sse_completed("started"),
        }],
        vec![StreamingSseChunk {
            gate: None,
            body: responses::sse_completed("steered"),
        }],
        vec![StreamingSseChunk {
            gate: None,
            body: responses::sse_completed("idle"),
        }],
    ])
    .await;
    let mut extensions = ExtensionRegistryBuilder::new();
    extensions.thread_lifecycle_contributor(Arc::new(ThreadIdle));
    let test = test_codex()
        .with_extensions(Arc::new(extensions.build()))
        .build_with_streaming_server(&server)
        .await?;
    for (name, retain, kind) in [
        ("started", true, Some(FunctionCallOutputKind::Delegation)),
        ("steered", true, Some(FunctionCallOutputKind::ToolResult)),
        ("ordinary", false, None),
    ] {
        let item = serde_json::from_value(serde_json::json!({
            "type": "function_call_output", "name": name,
            "namespace": "example", "output": "Inspect the failing tests.",
        }))?;
        let input = if retain {
            TurnInput::AnnotatedResponseItem(AnnotatedResponseItem {
                item,
                annotations: ResponseItemAnnotations { retain, kind },
            })
        } else {
            TurnInput::ResponseItem(item)
        };
        let request = TurnInputRequest::new(input);
        let submission = test.codex.start_or_steer_turn(request).await?;
        if name == "started" {
            assert!(matches!(submission, TurnInputSubmission::Started { .. }));
            server.wait_for_request_count(/*count*/ 1).await;
        } else {
            assert!(matches!(submission, TurnInputSubmission::Steered { .. }));
        }
    }
    release.send(()).expect("release active response");
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;

    ThreadIdle::wait(&test.codex).await;

    let request = TurnInputRequest::new(TurnInput::AnnotatedResponseItem(AnnotatedResponseItem {
        item: serde_json::from_value(serde_json::json!({
            "type": "function_call_output", "name": "idle",
            "namespace": "example", "output": "Report your findings.",
        }))?,
        annotations: ResponseItemAnnotations {
            retain: true,
            kind: Some(FunctionCallOutputKind::Automation),
        },
    }));
    assert!(matches!(
        test.codex.start_turn_if_idle(request).await?,
        StartIfIdleSubmission::Started { .. }
    ));
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    test.codex.shutdown_and_wait().await?;

    let history = codex_rollout::RolloutRecorder::get_rollout_history(
        &test.codex.rollout_path().expect("durable rollout"),
    )
    .await?;
    let retained = history
        .get_rollout_items()
        .iter()
        .filter_map(|item| {
            let codex_history::RolloutItem::ResponseItem(envelope) = item else {
                return None;
            };
            let codex_protocol::models::ResponseItem::FunctionCallOutput { name, .. } =
                &envelope.item
            else {
                return None;
            };
            Some((name.as_deref().unwrap(), envelope.is_always_retained()))
        })
        .collect::<Vec<_>>();
    assert_eq!(
        retained,
        vec![
            ("started", true),
            ("steered", true),
            ("ordinary", false),
            ("idle", true)
        ]
    );
    let output_kinds = history
        .get_rollout_items()
        .iter()
        .filter_map(|item| {
            let EventMsg::ItemCompleted(event) = item.event_msg()? else {
                return None;
            };
            let TurnItem::FunctionCallOutput(output) = &event.item else {
                return None;
            };
            Some((output.name.as_str(), output.kind, output.is_steer))
        })
        .collect::<Vec<_>>();
    assert_eq!(
        output_kinds,
        vec![
            ("started", Some(FunctionCallOutputKind::Delegation), false),
            ("steered", Some(FunctionCallOutputKind::ToolResult), true),
            ("ordinary", None, true),
            ("idle", Some(FunctionCallOutputKind::Automation), false),
        ]
    );
    for request in server.requests().await {
        let body: Value = serde_json::from_slice(&request)?;
        for item in body["input"].as_array().unwrap() {
            assert!(item.get("retain").is_none());
            if item["type"] == "function_call_output" {
                assert!(item.get("kind").is_none());
            }
            assert!(item.get("is_steer").is_none());
            assert!(item.get("client_authored").is_none());
        }
    }
    server.shutdown().await;
    Ok(())
}
