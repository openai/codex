//! Exercises how transcript checkpoints interact with model requests and turn completion.

use std::any::Any;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use crate::suite::agent_control::HostRuntime;
use crate::suite::scenarios::host_turn_admission::HostAdmission;
use assert_matches::assert_matches;
use codex_core::AgentExecutionGuard;
use codex_core::AgentRuntimeOwnership;
use codex_core::AgentTurnAdmission;
use codex_core::InheritedSessionId;
use codex_core::SuspendTurnOutcome;
use codex_core::TurnInput;
use codex_core::TurnInputRequest;
use codex_core::TurnInputSubmission;
use codex_features::Feature;
use codex_history::InitialHistory;
use codex_history::ResumedHistory;
use codex_protocol::AgentPath;
use codex_protocol::ResponseItemId;
use codex_protocol::ThreadId;
use codex_protocol::mcp::ClientMcpExtensions;
use codex_protocol::models::AgentMessageInputContent;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::InterAgentCommunication;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::SandboxPolicy;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::ThreadHistoryMode;
use codex_protocol::protocol::ThreadSettingsOverrides;
use codex_protocol::protocol::ThreadSource;
use codex_protocol::protocol::TurnSettingsUpdate;
use codex_protocol::protocol::TurnSettingsUpdateOutcome;
use codex_protocol::user_input::UserInput;
use codex_rollout::RolloutItem;
use codex_rollout::RolloutRecorder;
use codex_state::DirectionalThreadSpawnEdgeStatus;
use codex_thread_store::AppendThreadItemsParams;
use codex_thread_store::ArchiveThreadParams;
use codex_thread_store::CreateThreadParams;
use codex_thread_store::DeleteThreadParams;
use codex_thread_store::InMemoryThreadStore;
use codex_thread_store::ListThreadsParams;
use codex_thread_store::LoadThreadHistoryParams;
use codex_thread_store::PersistContext;
use codex_thread_store::ReadThreadByRolloutPathParams;
use codex_thread_store::ReadThreadParams;
use codex_thread_store::ResumeThreadParams;
use codex_thread_store::StoredThread;
use codex_thread_store::StoredThreadHistory;
use codex_thread_store::ThreadPage;
use codex_thread_store::ThreadStore;
use codex_thread_store::ThreadStoreFuture;
use codex_thread_store::ThreadStoreResult;
use codex_thread_store::UpdateThreadMetadataParams;
use core_test_support::apps_test_server::AppsTestServer;
use core_test_support::is_remote_test_environment;
use core_test_support::responses;
use core_test_support::streaming_sse::StreamingSseChunk;
use core_test_support::streaming_sse::start_streaming_sse_server;
use core_test_support::test_codex::test_codex;
use core_test_support::wait_for_event;
use core_test_support::wait_for_successful_turn;
use pretty_assertions::assert_eq;
use serde_json::json;
use test_case::test_case;
use tokio::sync::Barrier;
use tokio::sync::Mutex;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::time::timeout;

#[derive(Clone, Copy, PartialEq, Eq)]
enum CheckpointPolicy {
    Preparation,
    Background,
    Synchronous,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum InputKind {
    User,
    ToolOutput,
}

#[derive(Clone, Copy)]
enum InferenceCompletion {
    Response,
    Interrupt,
}

#[derive(Clone, Copy)]
enum FirstInputKind {
    User,
    InterAgentCommunication,
}

#[derive(Debug)]
struct PendingCheckpoint {
    thread_id: ThreadId,
    context: PersistContext,
    complete: oneshot::Sender<()>,
}

/// Records one checkpoint and gates it only when its persistence must be synchronous.
struct GatedCheckpointStore {
    inner: InMemoryThreadStore,
    policy: CheckpointPolicy,
    armed: AtomicBool,
    arm_on: Option<PersistContext>,
    checkpoint_context: Option<PersistContext>,
    checkpoints: mpsc::UnboundedSender<PendingCheckpoint>,
    next_flush: Mutex<Option<Arc<Barrier>>>,
}

macro_rules! delegate_store_methods {
    ($(fn $name:ident($param:ident: $params:ty) -> $result:ty;)*) => {
        $(fn $name(&self, $param: $params) -> ThreadStoreFuture<'_, $result> {
            ThreadStore::$name(&self.inner, $param)
        })*
    };
}

impl ThreadStore for GatedCheckpointStore {
    fn model_ids(&self) -> ThreadStoreResult<Arc<dyn codex_state::SessionModelIdStore>> {
        self.inner.model_ids()
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    delegate_store_methods! {
        fn create_thread(params: CreateThreadParams) -> ();
        fn resume_thread(params: ResumeThreadParams) -> Arc<Vec<RolloutItem>>;
        fn append_items(params: AppendThreadItemsParams) -> ();
        fn discard_thread(thread_id: ThreadId) -> ();
        fn load_history(params: LoadThreadHistoryParams) -> StoredThreadHistory;
        fn read_thread(params: ReadThreadParams) -> StoredThread;
        fn read_thread_by_rollout_path(params: ReadThreadByRolloutPathParams) -> StoredThread;
        fn list_threads(params: ListThreadsParams) -> ThreadPage;
        fn archive_thread(params: ArchiveThreadParams) -> ();
        fn unarchive_thread(params: ArchiveThreadParams) -> StoredThread;
        fn delete_thread(params: DeleteThreadParams) -> ();
        fn shutdown_thread(thread_id: ThreadId) -> ();
    }

    fn flush_thread(&self, thread_id: ThreadId) -> ThreadStoreFuture<'_, ()> {
        Box::pin(async move {
            let gate = self.next_flush.lock().await.take();
            if let Some(gate) = gate {
                // Let the test submit input while this flush is still in progress.
                gate.wait().await;
                gate.wait().await;
            }
            self.inner.flush_thread(thread_id).await
        })
    }

    fn update_thread_metadata(
        &self,
        params: UpdateThreadMetadataParams,
    ) -> ThreadStoreFuture<'_, Option<StoredThread>> {
        Box::pin(async move {
            if self.policy == CheckpointPolicy::Preparation {
                std::future::pending::<()>().await;
            }
            self.inner.update_thread_metadata(params).await
        })
    }

    fn record_thread_metadata(
        &self,
        params: UpdateThreadMetadataParams,
    ) -> ThreadStoreFuture<'_, ()> {
        Box::pin(async move { self.inner.update_thread_metadata(params).await.map(|_| ()) })
    }

    fn persist_thread(
        &self,
        thread_id: ThreadId,
        context: PersistContext,
    ) -> ThreadStoreFuture<'_, ()> {
        Box::pin(async move {
            if self.arm_on == Some(context) {
                self.armed.store(true, Ordering::SeqCst);
            }
            if self.policy == CheckpointPolicy::Preparation
                && context == PersistContext::ThreadPreparation
            {
                return Ok(());
            }
            let should_checkpoint = self
                .checkpoint_context
                .is_none_or(|checkpoint_context| checkpoint_context == context);
            if should_checkpoint && self.armed.swap(false, Ordering::SeqCst) {
                let (complete, completed) = oneshot::channel();
                self.checkpoints
                    .send(PendingCheckpoint {
                        thread_id,
                        context,
                        complete,
                    })
                    .expect("checkpoint receiver should stay alive");
                if self.policy == CheckpointPolicy::Synchronous
                    || !context.allows_background_persistence()
                {
                    completed.await.expect("test should complete checkpoint");
                }
            }
            self.inner.persist_thread(thread_id, context).await
        })
    }
}

#[test_case(CheckpointPolicy::Background, InputKind::User, InferenceCompletion::Response; "background_user_input")]
#[test_case(CheckpointPolicy::Synchronous, InputKind::User, InferenceCompletion::Response; "synchronous_store")]
#[test_case(CheckpointPolicy::Background, InputKind::ToolOutput, InferenceCompletion::Response; "tool_output_stays_synchronous")]
#[test_case(CheckpointPolicy::Background, InputKind::User, InferenceCompletion::Interrupt; "background_user_input_interrupts")]
#[test_case(CheckpointPolicy::Synchronous, InputKind::User, InferenceCompletion::Interrupt; "synchronous_store_interrupts")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn steered_input_checkpoint_controls_next_request(
    policy: CheckpointPolicy,
    input_kind: InputKind,
    inference_completion: InferenceCompletion,
) -> anyhow::Result<()> {
    let (first_completed, first_completion) = oneshot::channel();
    let (second_completed, second_completion) = oneshot::channel();
    let (server, _completions) = start_streaming_sse_server(vec![
        vec![
            StreamingSseChunk {
                gate: None,
                body: responses::sse(vec![
                    responses::ev_response_created("first"),
                    responses::ev_message_item_added("first-message", ""),
                    responses::ev_output_text_delta("original answer"),
                ]),
            },
            StreamingSseChunk {
                gate: Some(first_completion),
                body: responses::sse(vec![
                    responses::ev_assistant_message("first-message", "original answer"),
                    responses::ev_completed("first"),
                ]),
            },
        ],
        vec![StreamingSseChunk {
            gate: Some(second_completion),
            body: responses::sse(vec![
                responses::ev_response_created("second"),
                responses::ev_completed("second"),
            ]),
        }],
    ])
    .await;
    let (checkpoints, mut checkpoint_requests) = mpsc::unbounded_channel();
    let store = Arc::new(GatedCheckpointStore {
        inner: InMemoryThreadStore::default(),
        policy,
        armed: AtomicBool::new(false),
        arm_on: None,
        checkpoint_context: None,
        checkpoints,
        next_flush: Mutex::default(),
    });
    let base_url = format!("{}/v1", server.uri());
    let config_server = responses::start_mock_server().await;
    let test = test_codex()
        .with_thread_store(store.clone())
        .with_history_mode(ThreadHistoryMode::Legacy)
        .with_config(move |config| {
            config.model_provider.base_url = Some(base_url);
            // Tool outputs must wait for response completion even with interruption enabled.
            if matches!(inference_completion, InferenceCompletion::Response)
                && input_kind == InputKind::User
            {
                config
                    .features
                    .disable(Feature::InstantInterrupt)
                    .expect("disable interruption for response completion");
            } else {
                config
                    .features
                    .enable(Feature::InstantInterrupt)
                    .expect("enable interruption for steered input");
            }
        })
        .build_with_auto_env(&config_server)
        .await?;
    let first = test
        .codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "first prompt".to_string(),
            text_elements: Vec::new(),
        }]))
        .await?;
    let TurnInputSubmission::Started { turn_id, .. } = first else {
        panic!("first input should start a turn");
    };
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::AgentMessageContentDelta(_))
    })
    .await;
    store.armed.store(true, Ordering::SeqCst);
    let input = match input_kind {
        InputKind::User => TurnInputRequest::user_input(vec![UserInput::Text {
            text: "steered input".to_string(),
            text_elements: Vec::new(),
        }]),
        InputKind::ToolOutput => {
            TurnInputRequest::new(TurnInput::ResponseItem(serde_json::from_value(json!({
                "type": "function_call_output",
                "name": "send_message_to_thread",
                "namespace": "codex_app",
                "output": "steered input",
            }))?))
        }
    };
    assert_matches!(
        test.codex.start_or_steer_turn(input).await?,
        TurnInputSubmission::Steered { turn_id: actual, root_turn_id: root, user_item_uuid }
            if actual == turn_id && root == turn_id && user_item_uuid.is_some() == (input_kind == InputKind::User)
    );
    let first_completed = match inference_completion {
        InferenceCompletion::Response => {
            // Without preemption, steering waits for the existing inference stream.
            assert!(checkpoint_requests.try_recv().is_err());
            first_completed.send(()).expect("finish original inference");
            None
        }
        // Keep the first response gated until the follow-up request proves that
        // interruption, rather than server completion, advanced the turn.
        InferenceCompletion::Interrupt => Some(first_completed),
    };
    let checkpoint = timeout(Duration::from_secs(10), checkpoint_requests.recv())
        .await?
        .expect("Core should checkpoint the accepted input");
    assert_eq!(
        checkpoint.context,
        match input_kind {
            InputKind::User => PersistContext::SteeredUserInput,
            InputKind::ToolOutput => PersistContext::Standard,
        }
    );
    let should_overlap = policy == CheckpointPolicy::Background && input_kind == InputKind::User;
    if !should_overlap {
        assert!(
            timeout(
                Duration::from_millis(50),
                server.wait_for_request_count(/*count*/ 2)
            )
            .await
            .is_err()
        );
        checkpoint.complete.send(()).expect("complete checkpoint");
    }
    timeout(
        Duration::from_secs(10),
        server.wait_for_request_count(/*count*/ 2),
    )
    .await?;
    let requests = server.requests().await;
    assert_eq!(requests.len(), 2);
    assert!(!String::from_utf8_lossy(&requests[0]).contains("steered input"));
    assert!(String::from_utf8_lossy(&requests[1]).contains("steered input"));
    if let Some(first_completed) = first_completed {
        first_completed
            .send(())
            .expect("release interrupted response");
    }
    second_completed
        .send(())
        .expect("finish follow-up inference");
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    test.codex.shutdown_and_wait().await?;
    server.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn hosted_suspension_preserves_pending_agent_mail_once() -> anyhow::Result<()> {
    const ORIGINAL_PROMPT: &str = "Start work.";

    let (release_first, first) = oneshot::channel();
    let (_hold_second, second) = oneshot::channel();
    let (server, _) = start_streaming_sse_server(vec![
        vec![StreamingSseChunk {
            gate: Some(first),
            body: responses::sse_completed("first"),
        }],
        vec![StreamingSseChunk {
            gate: Some(second),
            body: responses::sse_completed("second"),
        }],
        vec![StreamingSseChunk {
            gate: None,
            body: responses::sse_completed("recovered"),
        }],
    ])
    .await;
    let (checkpoints, mut pending) = mpsc::unbounded_channel();
    let store = Arc::new(GatedCheckpointStore {
        inner: InMemoryThreadStore::default(),
        policy: CheckpointPolicy::Synchronous,
        armed: AtomicBool::new(true),
        arm_on: None,
        checkpoint_context: Some(PersistContext::SteeredUserInput),
        checkpoints,
        next_flush: Mutex::default(),
    });
    let base_url = format!("{}/v1", server.uri());
    let config_server = responses::start_mock_server().await;
    let test = test_codex()
        .with_thread_store(store.clone())
        .with_history_mode(ThreadHistoryMode::Legacy)
        .with_thread_extension(AgentRuntimeOwnership::Host)
        .with_thread_extension(Arc::new(HostRuntime) as Arc<dyn AgentTurnAdmission>)
        .with_config(move |config| {
            config.model_provider.base_url = Some(base_url);
            config
                .features
                .enable(Feature::MultiAgentV2)
                .expect("enable multi-agent V2");
            config
                .features
                .enable(Feature::WakeOnAgentMessages)
                .expect("enable agent-message wakes");
            config
                .features
                .disable(Feature::InstantInterrupt)
                .expect("hold mail during sampling");
            config.multi_agent_v2.disable_native_tools = true;
        })
        .build_with_auto_env(&config_server)
        .await?;
    let prompt = |text: &str| {
        TurnInputRequest::user_input(vec![UserInput::Text {
            text: text.into(),
            text_elements: vec![],
        }])
    };
    let mail = |id: &str, kind: &str| ResponseItem::AgentMessage {
        id: Some(ResponseItemId::with_suffix("amsg", id)),
        author: "/root/worker".into(),
        recipient: "/root".into(),
        content: vec![AgentMessageInputContent::InputText {
            text: format!("Message Type: {kind}\nPayload:\nDone."),
        }],
        internal_chat_message_metadata_passthrough: None,
    };
    let thread = &test.codex;
    let TurnInputSubmission::Started { turn_id, .. } =
        thread.start_or_steer_turn(prompt(ORIGINAL_PROMPT)).await?
    else {
        anyhow::bail!("expected a new turn");
    };
    timeout(
        Duration::from_secs(10),
        server.wait_for_request_count(/*count*/ 1),
    )
    .await?;

    // The sampler takes both inputs. Hold the steer checkpoint before the mail is recorded.
    let message = mail("note", "MESSAGE");
    thread.start_or_steer_turn(prompt("Update.")).await?;
    thread.inject_response_items(vec![message.clone()]).await?;
    release_first.send(()).expect("finish the first sample");
    let checkpoint = timeout(Duration::from_secs(10), pending.recv())
        .await?
        .expect("steer checkpoint");
    // A local daemon can still resume the original turn while handoff waits for the mail.
    assert_eq!(
        thread.interrupted_turn().await.map(|(id, ..)| id),
        (!is_remote_test_environment()).then(|| turn_id.clone())
    );
    assert_eq!(
        thread.suspend_turn_and_shutdown().await?,
        SuspendTurnOutcome::UnsupportedTask
    );
    thread.inject_response_items(vec![message.clone()]).await?;
    checkpoint.complete.send(()).expect("release the steer");
    timeout(
        Duration::from_secs(10),
        server.wait_for_request_count(/*count*/ 2),
    )
    .await?;
    let request: serde_json::Value = serde_json::from_slice(&server.requests().await[1])?;
    let delivered = request["input"]
        .as_array()
        .expect("model input")
        .iter()
        .filter(|item| item["type"] == "agent_message")
        .collect::<Vec<_>>();
    assert_eq!(
        responses::strip_metadata_from_json(json!(delivered)),
        json!([message])
    );

    // Equal text with a new ID is a separate delivery. Concurrent retries of the final
    // should leave a single copy in history even though the sample never finishes.
    let another = mail("another", "MESSAGE");
    let result = mail("final", "FINAL_ANSWER");
    thread.inject_response_items(vec![another.clone()]).await?;
    let send = || thread.inject_response_items(vec![result.clone()]);
    tokio::try_join!(send(), send())?;
    let late = mail("late", "MESSAGE");
    let flush = Arc::new(Barrier::new(/*n*/ 2));
    *store.next_flush.lock().await = Some(flush.clone());
    let inject = async {
        // Pass the preflight flush. Hold the cancelled worker's flush after the slot clears.
        flush.wait().await;
        *store.next_flush.lock().await = Some(flush.clone());
        // Keep the join deadline from expiring during injection.
        tokio::time::pause();
        flush.wait().await;
        flush.wait().await;
        assert!(!thread.has_active_turn().await);
        thread.inject_response_items(vec![late.clone()]).await?;
        assert!(!thread.has_active_turn().await);
        flush.wait().await;
        tokio::time::resume();
        Ok(())
    };
    let (outcome, ()) = timeout(Duration::from_secs(10), async {
        tokio::try_join!(thread.suspend_turn_and_shutdown(), inject)
    })
    .await??;
    assert_eq!(
        outcome,
        SuspendTurnOutcome::Suspended {
            turn_id: turn_id.clone()
        }
    );
    assert_eq!(server.requests().await.len(), 2);

    let history = test
        .thread_store
        .load_history(LoadThreadHistoryParams {
            thread_id: test.session_configured.thread_id,
            include_archived: false,
        })
        .await?;
    let saved = history
        .items
        .iter()
        .filter_map(|item| match item {
            RolloutItem::ResponseItem(envelope)
                if matches!(envelope.item, ResponseItem::AgentMessage { .. })
                    && envelope.item.id() != late.id() =>
            {
                Some(responses::strip_metadata(envelope.item.clone()))
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(saved, [message, another, result]);

    test.thread_manager.remove_thread(&history.thread_id).await;
    let mut options = test.start_thread_options().await;
    options.initial_history = InitialHistory::Resumed(ResumedHistory {
        history_revision: history.revision,
        conversation_id: history.thread_id,
        history: Arc::new(history.items),
        rollout_path: None,
    });
    options
        .thread_extension_init
        .insert(AgentRuntimeOwnership::Host);
    options
        .thread_extension_init
        .insert(Arc::new(HostRuntime) as Arc<dyn AgentTurnAdmission>);
    let resumed = test.thread_manager.start_thread(options).await?.thread;
    assert_eq!(
        resumed
            .recover_turn_if_idle(codex_core::RecoverTurnRequest {
                turn_id: turn_id.clone(),
                thread_settings: Default::default(),
                trace: None,
                prompt_cache_ttl: None,
                cyber_access_program: None,
            })
            .await?,
        codex_core::StartIfIdleSubmission::Started {
            user_item_uuid: None,
            root_turn_id: turn_id.clone(),
            turn_id,
        }
    );
    timeout(Duration::from_secs(10), wait_for_successful_turn(&resumed)).await?;
    let requests = server.requests().await;
    assert_eq!(requests.len(), 3);
    let request: serde_json::Value = serde_json::from_slice(&requests[2])?;
    let input = request["input"].as_array().expect("recovered model input");
    let prompts = input
        .iter()
        .filter(|item| item["role"] == "user")
        .filter_map(|item| item["content"].as_array())
        .flatten()
        .filter(|part| part["text"] == ORIGINAL_PROMPT);
    assert_eq!(prompts.count(), 1);
    let late_id = json!(late.id());
    let delivered = input
        .iter()
        .filter(|item| item["id"] == late_id)
        .collect::<Vec<_>>();
    assert_eq!(
        responses::strip_metadata_from_json(json!(delivered)),
        json!([late])
    );
    resumed.shutdown_and_wait().await?;
    server.shutdown().await;
    Ok(())
}

#[test_case(InferenceCompletion::Response; "next_turn")]
#[test_case(InferenceCompletion::Interrupt; "interrupt_during_task_checkpoint")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_corrections_stay_in_order_between_turns(
    completion: InferenceCompletion,
) -> anyhow::Result<()> {
    let server = responses::start_mock_server().await;
    let mut answer = responses::ev_assistant_message("answer", "Done.");
    answer["item"]["phase"] = json!("final_answer");
    let model = responses::mount_sse_sequence(
        &server,
        vec![
            responses::sse(vec![
                responses::ev_response_created("first"),
                answer,
                responses::ev_completed("first"),
            ]),
            responses::sse_completed("second"),
        ],
    )
    .await;
    let (checkpoints, mut checkpoint_requests) = mpsc::unbounded_channel();
    let store = Arc::new(GatedCheckpointStore {
        inner: InMemoryThreadStore::default(),
        policy: CheckpointPolicy::Synchronous,
        armed: AtomicBool::new(false),
        arm_on: None,
        checkpoint_context: Some(PersistContext::SteeredUserInput),
        checkpoints,
        next_flush: Mutex::default(),
    });
    let test = test_codex()
        .with_model("gpt-5.4")
        .with_thread_store(store.clone())
        .build_with_auto_env(&server)
        .await?;
    let mut options = test.start_thread_options().await;
    options.config.features.enable(Feature::MultiAgentV2)?;
    options.config.multi_agent_v2.disable_native_tools = true;
    options.thread_source = Some(ThreadSource::Subagent);
    options.session_source = Some(SessionSource::Custom("host".into()));
    let (admission, mut attempts) = mpsc::unbounded_channel();
    options
        .thread_extension_init
        .insert(AgentRuntimeOwnership::Host);
    options
        .thread_extension_init
        .insert(Arc::new(HostAdmission(admission)) as Arc<dyn AgentTurnAdmission>);
    options
        .thread_extension_init
        .insert(InheritedSessionId(test.session_configured.session_id));
    let worker = test.thread_manager.start_thread(options).await?.thread;
    let flush = Arc::new(Barrier::new(/*n*/ 2));
    *store.next_flush.lock().await = Some(flush.clone());
    worker
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "Work".into(),
            text_elements: vec![],
        }]))
        .await?;
    let (_, grant) = attempts.recv().await.expect("initial admission");
    assert!(grant.send(Ok(AgentExecutionGuard::new(()))).is_ok());
    // The first flush follows the final answer while the turn is still active.
    flush.wait().await;
    assert!(worker.has_active_turn().await);
    let mail = |text: &str| {
        InterAgentCommunication::new(
            AgentPath::root(),
            AgentPath::try_from("/root/worker").expect("worker path"),
            vec![],
            text.into(),
            /*trigger_turn*/ false,
        )
    };
    // The host checks for a retry while the first turn still owns this message.
    let mut queued = mail("First result").to_model_input_item();
    queued.set_id(Some(ResponseItemId::with_suffix("amsg", "result")));
    worker.inject_response_items(vec![queued.clone()]).await?;
    let before = worker.conversation_history_snapshot().await;
    assert!(!before.items().any(|item| item.id() == queued.id()));
    let task = TurnInputRequest::new(TurnInput::InterAgentCommunication(mail("Check main")));
    assert_eq!(
        worker.start_or_steer_turn(task).await?,
        TurnInputSubmission::Accepted
    );
    let mut correction = mail("Use release");
    correction.id = Some(ResponseItemId::with_suffix("amsg", "correction"));
    let correction = correction.to_model_input_item();
    worker
        .inject_response_items(vec![correction.clone()])
        .await?;
    // Hold the terminal flush after the active turn clears, before the task starts.
    *store.next_flush.lock().await = Some(flush.clone());
    flush.wait().await;
    flush.wait().await;
    assert!(!worker.has_active_turn().await);
    // Completion recorded the first result after the host's check. The correction
    // is still in the mailbox. Only the new message should be queued.
    let after = worker.conversation_history_snapshot().await;
    assert!(after.items().any(|item| item.id() == queued.id()));
    worker
        .inject_response_items(vec![
            queued,
            correction.clone(),
            mail("Use stable").to_model_input_item(),
        ])
        .await?;
    store.armed.store(true, Ordering::SeqCst);
    flush.wait().await;
    wait_for_successful_turn(&worker).await;
    // The follow-up now owns the mail but hasn't recorded it yet.
    let (_, grant) = attempts.recv().await.expect("follow-up admission");
    worker.inject_response_items(vec![correction]).await?;
    assert!(grant.send(Ok(AgentExecutionGuard::new(()))).is_ok());
    let checkpoint = checkpoint_requests
        .recv()
        .await
        .expect("follow-up checkpoint");
    match completion {
        InferenceCompletion::Response => checkpoint.complete.send(()).expect("release checkpoint"),
        InferenceCompletion::Interrupt => {
            // Hold the write past task cancellation, after the mailbox has drained.
            worker.submit(Op::Interrupt).await?;
            wait_for_event(&worker, |event| matches!(event, EventMsg::TurnAborted(_))).await;
            drop(checkpoint);
            worker
                .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
                    text: "Continue".into(),
                    text_elements: vec![],
                }]))
                .await?;
            let (_, grant) = attempts.recv().await.expect("resume admission");
            assert!(grant.send(Ok(AgentExecutionGuard::new(()))).is_ok());
        }
    }
    wait_for_successful_turn(&worker).await;
    worker.shutdown_and_wait().await?;
    let requests = model.requests();
    assert_eq!(requests.len(), 2);
    let items = requests[1].inputs_of_type("agent_message");
    let messages: Vec<_> = items
        .iter()
        .map(|item| item["content"][0]["text"].as_str().expect("message text"))
        .collect();
    assert_eq!(
        messages,
        [
            "First result",
            "Message Type: NEW_TASK\nTask name: /root/worker\nSender: /root\nPayload:\nCheck main",
            "Use release",
            "Use stable",
        ]
    );
    Ok(())
}

fn synchronous_store() -> Arc<GatedCheckpointStore> {
    let (checkpoints, _checkpoint_requests) = mpsc::unbounded_channel();
    Arc::new(GatedCheckpointStore {
        inner: InMemoryThreadStore::default(),
        policy: CheckpointPolicy::Synchronous,
        armed: AtomicBool::new(false),
        arm_on: None,
        checkpoint_context: None,
        checkpoints,
        next_flush: Mutex::default(),
    })
}

/// Without a final-answer item the mailbox is still open. A trigger that
/// arrives during the last flush must start a new turn with the sender's root.
#[tokio::test]
async fn trigger_during_final_flush_keeps_its_own_lineage() -> anyhow::Result<()> {
    let server = responses::start_mock_server().await;
    let model = responses::mount_sse_sequence(
        &server,
        vec![
            responses::sse(vec![responses::ev_completed("empty")]),
            responses::sse(vec![
                responses::ev_assistant_message("answer", "done"),
                responses::ev_completed("reply"),
            ]),
        ],
    )
    .await;
    let store = synchronous_store();
    let test = test_codex()
        .with_thread_store(store.clone())
        .with_history_mode(ThreadHistoryMode::Legacy)
        .build_with_auto_env(&server)
        .await?;
    let flush = Arc::new(Barrier::new(/*n*/ 2));
    *store.next_flush.lock().await = Some(Arc::clone(&flush));
    let TurnInputSubmission::Started { turn_id, .. } = test
        .codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "start".into(),
            text_elements: vec![],
        }]))
        .await?
    else {
        anyhow::bail!("expected a new turn");
    };

    timeout(Duration::from_secs(10), flush.wait()).await?;
    let mail = InterAgentCommunication::new(
        AgentPath::try_from("/root/worker").expect("valid agent path"),
        AgentPath::root(),
        vec![],
        "follow up".into(),
        /*trigger_turn*/ true,
    );
    let request = TurnInputRequest::new(TurnInput::InterAgentCommunication(mail)).on_start(
        codex_protocol::turn_input::TurnStartOptions {
            parent_turn_id: Some("sending-turn".into()),
            root_turn_id: Some("sender-root".into()),
            ..Default::default()
        },
    );
    let submitted = timeout(
        Duration::from_secs(10),
        test.codex.start_or_steer_turn(request),
    )
    .await;
    timeout(Duration::from_secs(10), flush.wait()).await?;
    assert_eq!(submitted??, TurnInputSubmission::Accepted);
    wait_for_successful_turn(&test.codex).await;
    let EventMsg::TurnStarted(next) = wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnStarted(_))
    })
    .await
    else {
        unreachable!()
    };
    assert_ne!(next.turn_id, turn_id);
    assert_eq!(next.root_turn_id.as_deref(), Some("sender-root"));
    wait_for_successful_turn(&test.codex).await;
    assert_eq!(model.requests().len(), 2);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn additional_context_is_replaced_when_a_steer_reopens_the_turn() -> anyhow::Result<()> {
    use codex_protocol::protocol::AdditionalContextEntry;
    use codex_protocol::protocol::AdditionalContextKind;
    use std::collections::BTreeMap;

    let server = responses::start_mock_server().await;
    let model = responses::mount_sse_sequence(
        &server,
        vec![
            responses::sse(vec![
                responses::ev_assistant_message("answer", "done"),
                responses::ev_completed("first"),
            ]),
            responses::sse(vec![responses::ev_completed("second")]),
        ],
    )
    .await;
    let store = synchronous_store();
    let test = test_codex()
        .with_pre_build_hook(|home| {
            std::fs::write(home.join("AGENTS.md"), "Use concise answers.")
                .expect("write global instructions");
        })
        .with_config(|config| {
            config
                .features
                .enable(Feature::AdditionalContextGetter)
                .expect("enable context getter");
        })
        .with_thread_store(store.clone())
        .with_history_mode(ThreadHistoryMode::Legacy)
        .build_with_auto_env(&server)
        .await?;
    let input = |key: &str| {
        TurnInputRequest::user_input(vec![UserInput::Text {
            text: format!("Read {key}."),
            text_elements: Vec::new(),
        }])
        .with_additional_context(BTreeMap::from([(
            key.to_owned(),
            AdditionalContextEntry::new("private".into(), AdditionalContextKind::Untrusted),
        )]))
    };
    let flush = Arc::new(Barrier::new(/*n*/ 2));
    *store.next_flush.lock().await = Some(Arc::clone(&flush));
    let TurnInputSubmission::Started {
        turn_id,
        root_turn_id,
        ..
    } = test.codex.start_or_steer_turn(input("one")).await?
    else {
        anyhow::bail!("expected a new turn");
    };
    timeout(Duration::from_secs(10), flush.wait()).await?;
    let steer = timeout(
        Duration::from_secs(10),
        test.codex.start_or_steer_turn(input("two")),
    )
    .await;
    flush.wait().await;
    assert_matches!(
        steer??,
        TurnInputSubmission::Steered { turn_id: actual, root_turn_id: root, user_item_uuid: Some(_) }
            if actual == turn_id && root == root_turn_id
    );
    wait_for_successful_turn(&test.codex).await;

    let requests = model.requests();
    assert_eq!(requests.len(), 2);
    assert!(requests[0].body_contains_text("Use concise answers."));
    let keys = requests[1]
        .inputs_of_type("function_call_output")
        .into_iter()
        .filter(|item| item["name"] == "deferred_world_state_keys")
        .map(|item| item["output"].clone())
        .collect::<Vec<_>>();
    assert_eq!(keys.len(), 2);
    for (index, expected) in keys.iter().zip(["one", "two"]) {
        let index: serde_json::Value = serde_json::from_str(index.as_str().unwrap())?;
        assert_eq!(index, json!({"keys": [expected]}));
    }
    Ok(())
}

#[test_case(false; "read_only_steer")]
#[test_case(true; "steer_with_patch")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn steer_during_final_flush_reaches_the_model_before_turn_completion(
    patch_after_steer: bool,
) -> anyhow::Result<()> {
    let server = responses::start_mock_server().await;
    let patch_response = |id, patch| {
        responses::sse(vec![
            responses::ev_response_created(id),
            responses::ev_apply_patch_custom_tool_call(id, patch),
            responses::ev_completed(id),
        ])
    };
    let answer_response = |id, answer| {
        responses::sse(vec![
            responses::ev_response_created(id),
            responses::ev_assistant_message(id, answer),
            responses::ev_completed(id),
        ])
    };
    let mut sequence = vec![
        patch_response(
            "patch-first",
            "*** Begin Patch\n*** Add File: before.txt\n+root\n*** Add File: nested/before.txt\n+nested\n*** End Patch",
        ),
        answer_response("first", "original answer"),
    ];
    if patch_after_steer {
        sequence.push(patch_response(
            "patch-second",
            "*** Begin Patch\n*** Add File: later.txt\n+ok\n*** End Patch",
        ));
    }
    sequence.push(answer_response("second", "answer to the steer"));
    let expected_requests = sequence.len();
    let responses = responses::mount_sse_sequence(&server, sequence).await;
    let mcp_server = responses::start_mock_server().await;
    let (calendar, startup) = AppsTestServer::mount_with_startup_control(&mcp_server).await?;
    let servers = serde_json::from_value(json!({
        "calendar": {
            "url": format!("{}/api/codex/ps/mcp", calendar.chatgpt_base_url),
            "enabled_tools": ["calendar_create_event"],
        }
    }))?;
    let store = synchronous_store();
    let test = test_codex()
        .with_config(move |config| {
            config.mcp_servers.set(servers).expect("configure calendar");
            config.mcp_optional_startup_grace = Duration::from_millis(50);
            config
                .features
                .enable(Feature::CwdRelativeTurnDiffs)
                .expect("enable cwd-relative turn diffs");
        })
        .with_thread_store(store.clone())
        .with_history_mode(ThreadHistoryMode::Legacy)
        .build_with_auto_env(&server)
        .await?;
    let user_message = |text: &str, client_id| {
        TurnInputRequest::new(TurnInput::UserInput {
            content: vec![UserInput::Text {
                text: text.to_string(),
                text_elements: Vec::new(),
            }],
            client_id,
        })
    };
    let flush = Arc::new(Barrier::new(/*n*/ 2));
    *store.next_flush.lock().await = Some(flush.clone());
    let prompt = user_message("use [$calendar](mcp://calendar)", /*client_id*/ None);
    let TurnInputSubmission::Started {
        turn_id,
        root_turn_id,
        ..
    } = test
        .codex
        .start_or_steer_turn(prompt.with_thread_settings(ThreadSettingsOverrides {
            approval_policy: Some(AskForApproval::Never),
            sandbox_policy: Some(SandboxPolicy::DangerFullAccess),
            ..Default::default()
        }))
        .await?
    else {
        panic!("expected a new turn");
    };

    // Pause the final flush after the first answer.
    timeout(Duration::from_secs(10), flush.wait()).await?;
    assert_eq!(responses.requests().len(), 2);
    let mut environment = test.executor_environment().request();
    environment.cwd = environment.cwd.join("nested")?;
    environment.workspace_roots = vec![environment.cwd.clone()];
    let (reply, outcome) = oneshot::channel();
    test.codex
        .submit(Op::TurnSettings {
            turn_id: turn_id.clone(),
            update: TurnSettingsUpdate {
                environments: Some(vec![environment]),
                ..Default::default()
            },
            reply,
        })
        .await?;
    assert_eq!(outcome.await?, TurnSettingsUpdateOutcome::Applied);

    let initial_attempts = startup.initialize_attempts();
    let release_reconnect = startup.hold_next_successful_initialize();
    test.codex.submit(Op::RefreshMcpServers).await?;
    timeout(Duration::from_secs(10), async {
        while startup.initialize_attempts() == initial_attempts {
            tokio::task::yield_now().await;
        }
    })
    .await?;

    let steer = timeout(
        Duration::from_secs(10),
        test.codex
            .start_or_steer_turn(user_message("late steer", Some("steer-id".to_string()))),
    )
    .await;
    flush.wait().await;
    assert_matches!(
        steer??,
        TurnInputSubmission::Steered { turn_id: actual, root_turn_id: root, user_item_uuid: Some(_) }
            if actual == turn_id && root == root_turn_id
    );

    // The first prompt's mention still requires calendar after the optional startup grace expires.
    assert!(
        timeout(
            Duration::from_millis(250),
            responses.wait_for_request(/*index*/ 2)
        )
        .await
        .is_err(),
        "the steered request must wait for calendar to reconnect"
    );
    release_reconnect.send(())?;

    let mut saw_steered_answer = false;
    let mut final_diff = String::new();
    let mut starts = 0;
    let mut client_ids = Vec::new();
    let EventMsg::TurnComplete(completed) = wait_for_event(&test.codex, |event| {
        match event {
            EventMsg::TurnStarted(_) => starts += 1,
            EventMsg::AgentMessage(message) if message.message == "answer to the steer" => {
                saw_steered_answer = true;
            }
            EventMsg::TurnDiff(event) if saw_steered_answer => {
                final_diff.clone_from(&event.unified_diff);
            }
            EventMsg::UserMessage(message) if message.message == "late steer" => {
                client_ids.push(message.client_id.clone());
            }
            _ => {}
        }
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await
    else {
        unreachable!();
    };
    assert_eq!(completed.turn_id, turn_id);
    assert_eq!(
        completed.last_agent_message.as_deref(),
        Some("answer to the steer")
    );
    let mut expected_headers = vec![
        "diff --git a/before.txt b/before.txt",
        "diff --git a/nested/before.txt b/nested/before.txt",
    ];
    if patch_after_steer {
        expected_headers.push("diff --git a/nested/later.txt b/nested/later.txt");
    }
    assert_eq!(
        final_diff
            .lines()
            .filter(|line| line.starts_with("diff --git"))
            .collect::<Vec<_>>(),
        expected_headers,
    );
    assert_eq!(starts, 1);
    assert_eq!(client_ids, [Some("steer-id".to_string())]);
    let requests = responses.requests();
    assert_eq!(requests.len(), expected_requests);
    assert_eq!(
        requests[2]
            .message_input_texts("user")
            .iter()
            .filter(|text| *text == "late steer")
            .count(),
        1
    );
    Ok(())
}

#[test_case(FirstInputKind::User; "user_input")]
#[test_case(FirstInputKind::InterAgentCommunication; "inter_agent_communication")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn preparation_and_first_sampling_do_not_wait_for_durable_metadata(
    input_kind: FirstInputKind,
) -> anyhow::Result<()> {
    let (complete, completion) = oneshot::channel();
    let (server, _completions) = start_streaming_sse_server(vec![vec![StreamingSseChunk {
        gate: Some(completion),
        body: responses::sse(vec![
            responses::ev_response_created("first"),
            responses::ev_completed("first"),
        ]),
    }]])
    .await;
    let (checkpoints, mut checkpoint_requests) = mpsc::unbounded_channel();
    let store = Arc::new(GatedCheckpointStore {
        inner: InMemoryThreadStore::default(),
        policy: CheckpointPolicy::Preparation,
        armed: AtomicBool::new(false),
        arm_on: None,
        checkpoint_context: None,
        checkpoints,
        next_flush: Mutex::default(),
    });
    let base_url = format!("{}/v1", server.uri());
    let config_server = responses::start_mock_server().await;
    let test = test_codex()
        .with_thread_store(store.clone())
        .with_history_mode(ThreadHistoryMode::Legacy)
        .with_config(move |config| config.model_provider.base_url = Some(base_url))
        .build_with_auto_env(&config_server)
        .await?;
    store.armed.store(true, Ordering::SeqCst);
    timeout(Duration::from_secs(10), test.codex.inject_response_items(vec![serde_json::from_value(json!({
        "type": "message", "role": "developer", "content": [{"type": "input_text", "text": "prepared context"}]
    }))?])).await??;
    assert!(checkpoint_requests.try_recv().is_err());
    match input_kind {
        FirstInputKind::User => {
            assert!(matches!(
                test.codex
                    .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
                        text: "first prompt".to_string(),
                        text_elements: Vec::new(),
                    }]))
                    .await?,
                TurnInputSubmission::Started { .. }
            ));
        }
        FirstInputKind::InterAgentCommunication => {
            test.codex
                .submit(Op::InterAgentCommunication {
                    communication: InterAgentCommunication::new(
                        AgentPath::try_from("/root/worker").expect("valid agent path"),
                        AgentPath::root(),
                        /*other_recipients*/ Vec::new(),
                        "first prompt".to_string(),
                        /*trigger_turn*/ true,
                    ),
                    start_options: Default::default(),
                })
                .await?;
        }
    }
    let checkpoint = timeout(Duration::from_secs(10), checkpoint_requests.recv())
        .await?
        .expect("first execution checkpoint");
    assert_eq!(
        checkpoint.context,
        match input_kind {
            FirstInputKind::User => PersistContext::TurnStart,
            // Mailbox work enters through the pending-input drain, even on its first turn.
            FirstInputKind::InterAgentCommunication => PersistContext::SteeredUserInput,
        }
    );
    timeout(
        Duration::from_secs(10),
        server.wait_for_request_count(/*count*/ 1),
    )
    .await?;
    let requests = server.requests().await;
    assert_eq!(requests.len(), 1);
    let request: serde_json::Value = serde_json::from_slice(&requests[0])?;
    let prepared_input = request["input"]
        .as_array()
        .expect("request input")
        .iter()
        .flat_map(|item| {
            item["content"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(move |content| {
                    let text = content["text"].as_str()?;
                    matches!(text, "prepared context" | "first prompt").then(|| {
                        (
                            item["role"]
                                .as_str()
                                .or_else(|| item["author"].as_str())
                                .expect("message role or agent author"),
                            text,
                        )
                    })
                })
        })
        .collect::<Vec<_>>();
    let first_input_author = match input_kind {
        FirstInputKind::User => "user",
        FirstInputKind::InterAgentCommunication => {
            let communication = request["input"]
                .as_array()
                .expect("request input")
                .iter()
                .find(|item| item["type"] == "agent_message")
                .expect("accepted communication should reach the model");
            assert_eq!(communication["recipient"], "/root");
            "/root/worker"
        }
    };
    assert_eq!(
        prepared_input,
        vec![
            ("developer", "prepared context"),
            (first_input_author, "first prompt")
        ]
    );
    drop(checkpoint.complete);
    complete.send(()).expect("complete inference");
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    Ok(())
}

#[test_case(ThreadHistoryMode::Legacy; "legacy")]
#[test_case(ThreadHistoryMode::Paginated; "paginated")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_preparation_is_durable_before_first_input_and_survives_restart(
    history_mode: ThreadHistoryMode,
) -> anyhow::Result<()> {
    const PREPARED_CONTEXT: &str = "prepared context persisted before first input";
    const FIRST_PROMPT: &str = "first prompt after restart";

    let server = responses::start_mock_server().await;
    let mock = responses::mount_sse_once(
        &server,
        responses::sse(vec![
            responses::ev_response_created("first-response"),
            responses::ev_assistant_message("first-message", "prepared context restored"),
            responses::ev_completed("first-response"),
        ]),
    )
    .await;
    let mut builder = test_codex().with_history_mode(history_mode);
    let initial = builder.build_with_auto_env(&server).await?;
    let prepared: ResponseItem = serde_json::from_value(json!({
        "type": "message",
        "id": "msg_preparation_before_input",
        "role": "developer",
        "content": [{"type": "input_text", "text": PREPARED_CONTEXT}],
    }))?;
    initial
        .codex
        .inject_response_items(vec![prepared.clone()])
        .await?;

    // Read disk before shutdown or a first turn can add another durability barrier.
    let rollout_path = initial.codex.rollout_path().expect("local rollout path");
    let (items, _, parse_errors) = RolloutRecorder::load_rollout_items(&rollout_path).await?;
    let persisted_preparation = items
        .into_iter()
        .filter_map(|item| match item {
            RolloutItem::ResponseItem(envelope) if envelope.item.id() == prepared.id() => {
                // Core preserves this ID and adds runtime turn/creation-time metadata.
                Some(responses::strip_metadata(envelope.item))
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!((parse_errors, persisted_preparation), (0, vec![prepared]));
    assert!(mock.requests().is_empty());

    initial.codex.shutdown_and_wait().await?;
    let thread_id = initial.session_configured.thread_id;
    initial.thread_manager.remove_thread(&thread_id).await;
    // Reopen persisted context by ID, which supports both local history modes.
    let store = codex_core::ThreadStoreBuilder::from_config(
        &initial.config,
        codex_core::init_state_db(&initial.config).await,
    )
    .build();
    let context = store
        .load_latest_model_context(LoadThreadHistoryParams {
            thread_id,
            include_archived: false,
        })
        .await?;
    let resumed = initial
        .thread_manager
        .resume_thread_with_history(
            initial.config.clone(),
            InitialHistory::Resumed(ResumedHistory {
                history_revision: None,
                conversation_id: context.thread_id,
                history: Arc::new(context.items),
                rollout_path: Some(rollout_path),
            }),
            initial.thread_manager.auth_manager(),
            /*parent_trace*/ None,
            ClientMcpExtensions::default(),
        )
        .await?;
    assert!(!Arc::ptr_eq(&initial.codex, &resumed.thread));
    resumed
        .thread
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: FIRST_PROMPT.to_string(),
            text_elements: Vec::new(),
        }]))
        .await?;
    wait_for_event(&resumed.thread, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    let input = mock.single_request().input();
    let prepared_input = input
        .iter()
        .flat_map(|item| {
            item["content"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(move |content| {
                    let text = content["text"].as_str()?;
                    matches!(text, PREPARED_CONTEXT | FIRST_PROMPT)
                        .then(|| (item["role"].as_str().expect("message role"), text))
                })
        })
        .collect::<Vec<_>>();
    assert_eq!(
        prepared_input,
        vec![("developer", PREPARED_CONTEXT), ("user", FIRST_PROMPT)]
    );
    resumed.thread.shutdown_and_wait().await?;
    Ok(())
}

#[derive(Clone, Copy)]
enum SpawnCaller {
    NativeV1,
    NativeV2,
}

#[test_case(SpawnCaller::NativeV1; "native_v1")]
#[test_case(SpawnCaller::NativeV2; "native_v2")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_spawn_discards_provisional_child(caller: SpawnCaller) -> anyhow::Result<()> {
    let server = responses::start_mock_server().await;
    let (checkpoints, mut checkpoint_requests) = mpsc::unbounded_channel();
    let store = Arc::new(GatedCheckpointStore {
        inner: InMemoryThreadStore::default(),
        policy: CheckpointPolicy::Synchronous,
        armed: AtomicBool::new(false),
        arm_on: Some(PersistContext::SubagentSpawn),
        checkpoint_context: Some(PersistContext::Standard),
        checkpoints,
        next_flush: Mutex::default(),
    });
    let test = test_codex()
        .with_thread_store(store)
        .with_history_mode(ThreadHistoryMode::Legacy)
        .with_config(move |config| {
            config.agent_max_depth = 1;
            if matches!(caller, SpawnCaller::NativeV2) {
                config
                    .features
                    .enable(Feature::MultiAgentV2)
                    .expect("enable V2");
            }
            config
                .features
                .enable(Feature::Collab)
                .expect("enable collaboration");
        })
        .build_with_auto_env(&server)
        .await?;
    let (namespace, arguments) = match caller {
        SpawnCaller::NativeV1 => (
            "multi_agent_v1",
            json!({"message":"child startup task", "task_name":"worker", "fork_context":true}),
        ),
        SpawnCaller::NativeV2 => (
            "collaboration",
            json!({"message":"child startup task", "task_name":"worker", "fork_turns":"all"}),
        ),
    };
    responses::mount_sse_once(
        &server,
        responses::sse(vec![
            responses::ev_function_call_with_namespace(
                "spawn-checkpoint",
                namespace,
                "spawn_agent",
                &arguments.to_string(),
            ),
            responses::ev_completed("parent-spawn"),
        ]),
    )
    .await;

    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "parent context to inherit".to_string(),
            text_elements: Vec::new(),
        }]))
        .await?;
    let checkpoint = timeout(Duration::from_secs(10), checkpoint_requests.recv())
        .await?
        .expect("child history should reach its durability barrier");
    let child = test.thread_manager.get_thread(checkpoint.thread_id).await?;
    let state_db = codex_core::init_state_db(&test.config)
        .await
        .expect("state db should be enabled");

    test.codex.submit(Op::Interrupt).await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnAborted(_))
    })
    .await;
    timeout(Duration::from_secs(10), child.wait_until_terminated()).await?;
    timeout(Duration::from_secs(10), async {
        while test
            .thread_manager
            .get_thread(checkpoint.thread_id)
            .await
            .is_ok()
        {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    timeout(Duration::from_secs(10), async {
        loop {
            let open_children = state_db
                .list_thread_spawn_children_with_status(
                    test.session_configured.thread_id,
                    DirectionalThreadSpawnEdgeStatus::Open,
                )
                .await?;
            let closed_children = state_db
                .list_thread_spawn_children_with_status(
                    test.session_configured.thread_id,
                    DirectionalThreadSpawnEdgeStatus::Closed,
                )
                .await?;
            if open_children.is_empty() && closed_children == vec![checkpoint.thread_id] {
                return Ok::<(), anyhow::Error>(());
            }
            tokio::task::yield_now().await;
        }
    })
    .await??;

    test.codex.shutdown_and_wait().await?;
    Ok(())
}
