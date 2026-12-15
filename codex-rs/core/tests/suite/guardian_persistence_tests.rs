//! Checks Guardian persistence boundaries without blocking unrelated turn progress.

use codex_core::TurnInputRequest;
use codex_core::TurnInputSubmission;
use codex_core::config::Constrained;
use codex_history::RolloutItem;
use codex_protocol::ThreadId;
use codex_protocol::config_types::ApprovalsReviewer;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::ThreadHistoryMode;
use codex_protocol::protocol::ThreadSource;
use codex_protocol::turn_input::TurnInput;
use codex_protocol::user_input::UserInput;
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
use codex_thread_store::StoredModelContext;
use codex_thread_store::StoredThread;
use codex_thread_store::StoredThreadHistory;
use codex_thread_store::ThreadPage;
use codex_thread_store::ThreadStore;
use codex_thread_store::ThreadStoreError;
use codex_thread_store::ThreadStoreFuture;
use codex_thread_store::ThreadStoreResult;
use codex_thread_store::UpdateThreadMetadataParams;
use core_test_support::responses;
use core_test_support::streaming_sse::StreamingSseChunk;
use core_test_support::streaming_sse::start_streaming_sse_server;
use core_test_support::test_codex::test_codex;
use core_test_support::wait_for_event;
use pretty_assertions::assert_eq;
use serde_json::json;
use std::any::Any;
use std::sync::Arc;
use std::time::Duration;
use test_case::test_case;
use tokio::sync::Mutex;
use tokio::sync::Notify;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::time::timeout;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SaveMode {
    FlushOnly,
    Background,
    RejectEnqueueThenAppend,
    Saturated,
}

struct PendingSave {
    requests: usize,
    history: StoredModelContext,
    complete: oneshot::Sender<()>,
}

#[derive(Default)]
struct ReviewerSaves {
    thread_id: Option<ThreadId>,
    reviews: usize,
    requests: usize,
    writes: Vec<oneshot::Receiver<()>>,
    completed_writes: usize,
    writes_at_shutdown: Option<usize>,
    full_queue: Option<(tokio::time::Instant, mpsc::Receiver<&'static str>)>,
}

struct GatedReviewerStore {
    mode: SaveMode,
    awaiting_write: Notify,
    inner: InMemoryThreadStore,
    reviewer: Mutex<ReviewerSaves>,
    saves: mpsc::UnboundedSender<PendingSave>,
    reads: Option<mpsc::UnboundedSender<oneshot::Sender<()>>>,
}

macro_rules! delegate_store_methods {
    ($(fn $name:ident($param:ident: $params:ty) -> $result:ty;)*) => {
        $(fn $name(&self, $param: $params) -> ThreadStoreFuture<'_, $result> {
            ThreadStore::$name(&self.inner, $param)
        })*
    };
}

impl ThreadStore for GatedReviewerStore {
    fn model_ids(&self) -> ThreadStoreResult<Arc<dyn codex_state::SessionModelIdStore>> {
        self.inner.model_ids()
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    delegate_store_methods! {
        fn resume_thread(params: ResumeThreadParams) -> Arc<Vec<RolloutItem>>;
        fn discard_thread(thread_id: ThreadId) -> ();
        fn load_history(params: LoadThreadHistoryParams) -> StoredThreadHistory;
        fn read_thread(params: ReadThreadParams) -> StoredThread;
        fn read_thread_by_rollout_path(params: ReadThreadByRolloutPathParams) -> StoredThread;
        fn list_threads(params: ListThreadsParams) -> ThreadPage;
        fn update_thread_metadata(params: UpdateThreadMetadataParams) -> Option<StoredThread>;
        fn archive_thread(params: ArchiveThreadParams) -> ();
        fn unarchive_thread(params: ArchiveThreadParams) -> StoredThread;
        fn delete_thread(params: DeleteThreadParams) -> ();
    }

    fn create_thread(&self, params: CreateThreadParams) -> ThreadStoreFuture<'_, ()> {
        Box::pin(async move {
            if params.thread_source == Some(ThreadSource::GuardianReview) {
                self.reviewer.lock().await.thread_id = Some(params.thread_id);
            }
            ThreadStore::create_thread(&self.inner, params).await
        })
    }

    fn append_items(&self, params: AppendThreadItemsParams) -> ThreadStoreFuture<'_, ()> {
        Box::pin(async move {
            if self.mode == SaveMode::RejectEnqueueThenAppend
                && params
                    .items
                    .iter()
                    .filter_map(RolloutItem::event_msg)
                    .any(|event| matches!(event, EventMsg::TurnComplete(_)))
            {
                let reviewer = self.reviewer.lock().await;
                if reviewer.thread_id == Some(params.thread_id) && reviewer.reviews == 1 {
                    return Err(ThreadStoreError::Internal {
                        message: "terminal append failed".into(),
                    });
                }
            }
            ThreadStore::append_items(&self.inner, params).await
        })
    }

    fn persist_thread(
        &self,
        thread_id: ThreadId,
        context: PersistContext,
    ) -> ThreadStoreFuture<'_, ()> {
        if context != PersistContext::PrivateGuardianCompletion {
            return self.inner.persist_thread(thread_id, context);
        }
        Box::pin(async move {
            assert!(context.allows_background_persistence());
            {
                let mut reviewer = self.reviewer.lock().await;
                assert_eq!(reviewer.thread_id, Some(thread_id));
                reviewer.requests += 1;
            }
            if self.mode == SaveMode::FlushOnly {
                return Err(ThreadStoreError::Unsupported {
                    operation: "background checkpoint",
                });
            }
            if self.mode == SaveMode::RejectEnqueueThenAppend {
                return Err(ThreadStoreError::Retryable {
                    message: "review writer queue full".into(),
                });
            }
            if self.mode == SaveMode::Saturated {
                // Only the test can free capacity, after the fallback flush has started.
                let (tx, rx) = mpsc::channel(1);
                tx.try_send("occupied").expect("fill writer queue");
                self.reviewer.lock().await.full_queue = Some((tokio::time::Instant::now(), rx));
                tx.send("checkpoint").await.expect("enqueue checkpoint");
                panic!("timed-out admission resumed");
            }
            self.checkpoint(thread_id, self.mode).await
        })
    }

    fn shutdown_thread(&self, thread_id: ThreadId) -> ThreadStoreFuture<'_, ()> {
        Box::pin(async move {
            self.drain(thread_id).await;
            self.inner.shutdown_thread(thread_id).await?;
            let mut reviewer = self.reviewer.lock().await;
            if reviewer.thread_id == Some(thread_id) {
                reviewer.writes_at_shutdown = Some(reviewer.completed_writes);
            }
            Ok(())
        })
    }

    fn load_latest_model_context(
        &self,
        params: LoadThreadHistoryParams,
    ) -> ThreadStoreFuture<'_, StoredModelContext> {
        Box::pin(async move {
            if let Some(reads) = &self.reads {
                let (complete, completed) = oneshot::channel();
                reads.send(complete).expect("read receiver");
                completed.await.expect("release the sender read");
            }
            ThreadStore::load_latest_model_context(&self.inner, params).await
        })
    }

    fn flush_thread(&self, thread_id: ThreadId) -> ThreadStoreFuture<'_, ()> {
        Box::pin(async move {
            self.drain(thread_id).await;
            self.checkpoint(thread_id, SaveMode::FlushOnly).await
        })
    }
}

impl GatedReviewerStore {
    async fn drain(&self, thread_id: ThreadId) {
        let writes = {
            let mut reviewer = self.reviewer.lock().await;
            if reviewer.thread_id != Some(thread_id) || reviewer.writes.is_empty() {
                return;
            }
            std::mem::take(&mut reviewer.writes)
        };
        for completed in writes {
            self.awaiting_write.notify_one();
            completed.await.expect("finish the queued save");
            self.reviewer.lock().await.completed_writes += 1;
        }
    }

    async fn checkpoint(&self, thread_id: ThreadId, mode: SaveMode) -> ThreadStoreResult<()> {
        if self.reviewer.lock().await.thread_id != Some(thread_id) {
            return self.inner.flush_thread(thread_id).await;
        }
        let history = self
            .inner
            .load_latest_model_context(LoadThreadHistoryParams {
                thread_id,
                include_archived: true,
            })
            .await?;
        let reviews = history.items.iter().filter(|item| matches!(
            item, RolloutItem::ResponseItem(item)
                if matches!(&item.item, ResponseItem::Message { role, .. } if role == "assistant")
        )).count();
        // A flush with no new decision only drains earlier checkpoints.
        let completed = {
            let mut reviewer = self.reviewer.lock().await;
            if reviews <= reviewer.reviews {
                None
            } else {
                reviewer.reviews = reviews;
                let (complete, completed) = oneshot::channel();
                self.saves
                    .send(PendingSave {
                        requests: reviewer.requests,
                        history,
                        complete,
                    })
                    .expect("save receiver");
                if mode == SaveMode::Background {
                    reviewer.writes.push(completed);
                    return Ok(());
                }
                Some(completed)
            }
        };
        if let Some(completed) = completed {
            completed.await.expect("release the reviewer save");
        }
        self.inner.flush_thread(thread_id).await
    }
}

#[test_case(SaveMode::Saturated; "cancels a blocked enqueue before flushing and honors interruption")]
#[test_case(SaveMode::FlushOnly; "flushes unsupported requests and honors interruption on reuse")]
#[test_case(SaveMode::RejectEnqueueThenAppend; "flushes after enqueue and append failures")]
#[test_case(SaveMode::Background; "queues saves by default and drains them at shutdown")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guardian_checkpoints_each_completed_review(mode: SaveMode) -> anyhow::Result<()> {
    core_test_support::skip_if_no_network!(Ok(()));
    core_test_support::skip_if_wine_exec!(Ok(()), "uses the Unix command approval harness");
    let server = responses::start_mock_server().await;
    let (saves, mut pending_saves) = mpsc::unbounded_channel();
    let store = Arc::new(GatedReviewerStore {
        inner: InMemoryThreadStore::default(),
        reviewer: Mutex::new(ReviewerSaves::default()),
        mode,
        awaiting_write: Notify::new(),
        saves,
        reads: None,
    });
    let test = test_codex()
        .with_thread_store(store.clone())
        .with_history_mode(ThreadHistoryMode::Legacy)
        .with_config(|config| {
            config.permissions.approval_policy = Constrained::allow_any(AskForApproval::OnRequest);
            config.approvals_reviewer = ApprovalsReviewer::AutoReview;
        })
        .build_with_auto_env(&server)
        .await?;
    let command = json!({
        "cmd": "true", "sandbox_permissions": "require_escalated",
        "justification": "Run the authorized command.",
    })
    .to_string();
    let approval = r#"{"risk_level":"low","user_authorization":"high","outcome":"allow"}"#;
    let mut turns = Vec::new();
    for index in 0..2 {
        turns.push(responses::sse(vec![
            responses::ev_function_call(&format!("command-{index}"), "exec_command", &command),
            responses::ev_completed(&format!("parent-{index}")),
        ]));
        turns.push(responses::sse(vec![
            responses::ev_assistant_message(&format!("review-{index}"), approval),
            responses::ev_completed(&format!("guardian-{index}")),
        ]));
    }
    if !matches!(mode, SaveMode::FlushOnly | SaveMode::Saturated) {
        turns.push(responses::sse(vec![responses::ev_completed("parent-done")]));
    }
    let mock = responses::mount_sse_sequence(&server, turns).await;
    let submission = test
        .codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "Run both commands.".to_owned(),
            text_elements: Vec::new(),
        }]))
        .await?;

    let mut reviewer_id = None;
    let mut queued = Vec::new();
    for review in 1..=2 {
        let pending = timeout(Duration::from_secs(10), pending_saves.recv())
            .await?
            .expect("review save");
        assert_eq!(
            pending.history.items.iter().find_map(|item| match item {
                RolloutItem::SessionMeta(meta) => Some(meta.meta.history_mode),
                _ => None,
            }),
            Some(ThreadHistoryMode::Paginated)
        );
        assert_eq!(
            *reviewer_id.get_or_insert(pending.history.thread_id),
            pending.history.thread_id
        );
        let completions = pending
            .history
            .items
            .iter()
            .filter_map(RolloutItem::event_msg)
            .filter(|event| matches!(event, EventMsg::TurnComplete(_)))
            .count();
        let expected = match mode {
            // The first append succeeds but its enqueue fails. The second append
            // fails, so neither count should advance.
            SaveMode::RejectEnqueueThenAppend => (1, 1),
            SaveMode::Background | SaveMode::FlushOnly | SaveMode::Saturated => (review, review),
        };
        assert_eq!((completions, pending.requests), expected);
        if mode == SaveMode::Saturated {
            // The flush must have cancelled the sender. Freeing capacity cannot publish
            // a second save behind the flush, even when the reviewer is reused.
            let (started, mut queue) = store
                .reviewer
                .lock()
                .await
                .full_queue
                .take()
                .expect("full queue");
            assert!(
                started.elapsed() < Duration::from_secs(2),
                "admission must be bounded"
            );
            assert_eq!(queue.try_recv(), Ok("occupied"));
            assert_eq!(
                queue.try_recv(),
                Err(mpsc::error::TryRecvError::Disconnected)
            );
        }
        if matches!(mode, SaveMode::FlushOnly | SaveMode::Saturated) && review == 2 {
            let TurnInputSubmission::Started { turn_id, .. } = &submission else {
                panic!("expected a new turn");
            };
            test.codex.submit(Op::Interrupt).await?;
            timeout(Duration::from_secs(10), async {
                while test.codex.current_turn_model(turn_id).await.is_some() {
                    tokio::task::yield_now().await;
                }
            })
            .await?;
            pending.complete.send(()).expect("release the blocked save");
            wait_for_event(&test.codex, |event| {
                assert!(!matches!(event, EventMsg::ExecCommandBegin(_)));
                matches!(event, EventMsg::TurnAborted(_))
            })
            .await;
            test.codex.shutdown_and_wait().await?;
            assert_eq!(mock.requests().len(), 4);
            return Ok(());
        }
        if mode == SaveMode::Background {
            queued.push(pending.complete);
        } else {
            // Synchronous saves must finish before the parent can consume the approval.
            assert!(
                timeout(
                    Duration::from_millis(50),
                    wait_for_event(&test.codex, |event| {
                        matches!(event, EventMsg::ExecCommandBegin(_))
                    })
                )
                .await
                .is_err()
            );
            assert_eq!(mock.requests().len(), review * 2);
            pending.complete.send(()).expect("finish save");
        }
        wait_for_event(&test.codex, |event| {
            matches!(event, EventMsg::ExecCommandEnd(_))
        })
        .await;
    }
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    assert_eq!(mock.requests().len(), 5);
    let shutdown = test.codex.shutdown_and_wait();
    tokio::pin!(shutdown);
    // Either flush or shutdown can drain writes. Release one at a time and
    // check the reviewer's own shutdown boundary before releasing the next.
    for (completed, complete) in queued.into_iter().enumerate() {
        tokio::select! {
            result = &mut shutdown => panic!("shutdown returned before writes drained: {result:?}"),
            waiting = timeout(Duration::from_secs(10), store.awaiting_write.notified()) => waiting?,
        }
        let reviewer = store.reviewer.lock().await;
        assert_eq!(
            (reviewer.completed_writes, reviewer.writes_at_shutdown),
            (completed, None)
        );
        complete.send(()).expect("finish queued save");
    }
    timeout(Duration::from_secs(10), shutdown).await??;
    if mode == SaveMode::Background {
        assert_eq!(store.reviewer.lock().await.writes_at_shutdown, Some(2));
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sender_history_read_does_not_block_turn_completion() -> anyhow::Result<()> {
    core_test_support::skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let (finish, gate) = oneshot::channel();
    let (streaming, _) = start_streaming_sse_server(vec![
        vec![StreamingSseChunk {
            gate: Some(gate),
            body: responses::sse(vec![responses::ev_completed("first")]),
        }],
        vec![StreamingSseChunk {
            gate: None,
            body: responses::sse(vec![responses::ev_completed("delivery")]),
        }],
    ])
    .await;
    let (saves, _pending_saves) = mpsc::unbounded_channel();
    let (reads, mut pending_reads) = mpsc::unbounded_channel();
    let store = Arc::new(GatedReviewerStore {
        inner: InMemoryThreadStore::default(),
        reviewer: Mutex::new(ReviewerSaves::default()),
        mode: SaveMode::FlushOnly,
        awaiting_write: Notify::new(),
        saves,
        reads: Some(reads),
    });
    let base_url = format!("{}/v1", streaming.uri());
    let test = test_codex()
        .with_thread_store(store.clone())
        .with_config(move |config| config.model_provider.base_url = Some(base_url))
        .build_with_auto_env(&server)
        .await?;
    let first = test
        .codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "Inspect staging.".to_owned(),
            text_elements: Vec::new(),
        }]))
        .await?;
    streaming.wait_for_request_count(/*count*/ 1).await;
    let source = ThreadId::new();
    let delivery: ResponseItem = serde_json::from_value(json!({
        "type": "function_call_output", "id": "delivery",
        "name": "send_message", "namespace": "cloud_threads",
        "output": format!("<codex_delegation><source_thread_id>{source}</source_thread_id><input>Inspect.</input></codex_delegation>"),
    }))?;
    let codex = Arc::clone(&test.codex);
    let admission = tokio::spawn(async move {
        codex
            .start_or_steer_turn(TurnInputRequest::new(TurnInput::ResponseItem(delivery)))
            .await
    });
    let read = timeout(Duration::from_secs(/*secs*/ 3), pending_reads.recv())
        .await?
        .expect("sender read");
    finish.send(()).expect("finish first turn");
    // This must finish before the five-second sender-read timeout. Completion and
    // cancellation both need the active-turn lock; submission-loop interrupts are serial.
    timeout(
        Duration::from_secs(/*secs*/ 3),
        wait_for_event(&test.codex, |event| {
            matches!(event, EventMsg::TurnComplete(_))
        }),
    )
    .await?;
    read.send(()).expect("release sender read");
    let accepted = timeout(Duration::from_secs(/*secs*/ 3), admission).await???;
    assert_ne!(accepted, first);
    let TurnInputSubmission::Started { turn_id, .. } = accepted else {
        panic!("delivery must start a new turn after the first finishes");
    };
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    let history = test.codex.conversation_history_snapshot().await;
    let evidence = history
        .retained_context()
        .expect("retained context")
        .sender_user_messages()
        .expect("explicit missing sender evidence");
    assert_eq!(evidence.receiver_turn_id, turn_id);
    assert_eq!(evidence.receiver_message_id, "delivery");
    assert!(
        evidence
            .text
            .contains("No sender user messages are available.")
    );
    assert_eq!(store.inner.calls().await.load_latest_model_context, 1);
    test.codex.shutdown_and_wait().await?;
    streaming.shutdown().await;
    Ok(())
}
