#![cfg(test)]

//! Exercises spawn cleanup against real SQLite graph writes with controlled acknowledgements.
//! Publication must survive caller cancellation and finish before cleanup closes the edge.

use super::*;
use codex_agent_graph_store::AgentGraphStore;
use codex_agent_graph_store::AgentGraphStoreError;
use codex_agent_graph_store::AgentGraphStoreFuture;
use codex_agent_graph_store::LocalAgentGraphStore;
use codex_agent_graph_store::ThreadSpawnEdgeStatus;
use codex_core_plugins::CompositePluginProvider;
use opentelemetry::trace::TracerProvider as _;
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::trace::SdkTracerProvider;
use opentelemetry_sdk::trace::SpanData;
use opentelemetry_sdk::trace::SpanExporter;
use pretty_assertions::assert_eq;
use tracing::Instrument;
use tracing_subscriber::layer::SubscriberExt;

#[derive(Clone, Copy)]
enum PublicationHistory {
    Local,
    InMemory,
}

#[derive(Clone, Copy)]
enum SpawnEdgeFailure {
    CancelledBeforeCommit,
    CancelledBeforeAck,
    ErrorAfterCommit,
}

enum SkippedPublication {
    Ephemeral,
    NoParent,
}

struct FaultingGraphStore {
    inner: LocalAgentGraphStore,
    failure: SpawnEdgeFailure,
    started: CancellationToken,
    held: CancellationToken,
    release: CancellationToken,
    cancelled: CancellationToken,
    close_attempted: CancellationToken,
}

impl FaultingGraphStore {
    async fn hold_write(&self) {
        self.held.cancel();
        self.release.cancelled().await;
    }
}

impl AgentGraphStore for FaultingGraphStore {
    #[tracing::instrument(name = "test_agent_graph_store_upsert", skip_all)]
    fn upsert_thread_spawn_edge(
        &self,
        parent: ThreadId,
        child: ThreadId,
        status: ThreadSpawnEdgeStatus,
    ) -> AgentGraphStoreFuture<'_, ()> {
        Box::pin(async move {
            let cancellation_guard = self.cancelled.clone().drop_guard();
            self.started.cancel();
            if matches!(self.failure, SpawnEdgeFailure::CancelledBeforeCommit) {
                self.hold_write().await;
            }
            self.inner
                .upsert_thread_spawn_edge(parent, child, status)
                .await?;
            if matches!(self.failure, SpawnEdgeFailure::CancelledBeforeAck) {
                self.hold_write().await;
            }
            cancellation_guard.disarm();
            match self.failure {
                SpawnEdgeFailure::CancelledBeforeCommit | SpawnEdgeFailure::CancelledBeforeAck => {
                    Ok(())
                }
                SpawnEdgeFailure::ErrorAfterCommit => Err(AgentGraphStoreError::Internal {
                    message: "injected response loss after successful commit".to_string(),
                }),
            }
        })
    }

    fn set_thread_spawn_edge_status(
        &self,
        child: ThreadId,
        status: ThreadSpawnEdgeStatus,
    ) -> AgentGraphStoreFuture<'_, ()> {
        self.close_attempted.cancel();
        self.inner.set_thread_spawn_edge_status(child, status)
    }

    fn list_thread_spawn_children(
        &self,
        parent: ThreadId,
        status: Option<ThreadSpawnEdgeStatus>,
    ) -> AgentGraphStoreFuture<'_, Vec<ThreadId>> {
        self.inner.list_thread_spawn_children(parent, status)
    }

    fn list_thread_spawn_descendants(
        &self,
        root: ThreadId,
        status: Option<ThreadSpawnEdgeStatus>,
    ) -> AgentGraphStoreFuture<'_, Vec<ThreadId>> {
        self.inner.list_thread_spawn_descendants(root, status)
    }
}

async fn publication_harness(
    failure: SpawnEdgeFailure,
    history: PublicationHistory,
    generate_child_id: impl Fn(ThreadId) -> ThreadId + Send + Sync + 'static,
) -> (AgentControlHarness, Arc<FaultingGraphStore>) {
    let mut harness = AgentControlHarness::new().await;
    let graph = Arc::new(FaultingGraphStore {
        inner: LocalAgentGraphStore::new(harness.state_db.clone().expect("state db")),
        failure,
        started: CancellationToken::new(),
        held: CancellationToken::new(),
        release: CancellationToken::new(),
        cancelled: CancellationToken::new(),
        close_attempted: CancellationToken::new(),
    });
    harness.manager = ThreadManager::new(
        &harness.config,
        crate::build_startup_models(
            &harness.config,
            harness.manager.auth_manager(),
            "spawn-publication-cleanup-test".to_string(),
            crate::test_support::fixed_model_catalog(harness.manager.get_models_manager()),
        ),
        crate::CodexAppsToolsCache::default(),
        Arc::new(CompositePluginProvider::local_and_remote()),
        SessionSource::Exec,
        harness.manager.environment_manager(),
        empty_extension_registry(),
        Arc::new(crate::test_support::EmptyUserInstructionsProvider),
        /*analytics_events_client*/ None,
        harness.manager.image_store(),
        match history {
            PublicationHistory::Local => {
                crate::ThreadStoreBuilder::from_config(&harness.config, harness.state_db.clone())
                    .build()
            }
            PublicationHistory::InMemory => Arc::new(InMemoryThreadStore::default()),
        },
        Some(graph.clone()),
        /*attestation_provider*/ None,
        /*external_time_provider*/ None,
    )
    .with_child_thread_id_generator(generate_child_id);
    harness.control = harness.manager.agent_control();
    (harness, graph)
}

async fn spawn_publication_child(
    harness: &AgentControlHarness,
    parent: ThreadId,
    options: SpawnAgentOptions,
) -> CodexResult<ThreadId> {
    harness
        .control
        .spawn_agent_internal(
            harness.config.clone(),
            spawn::SpawnInitialInput::UserInput(text_input("child task")),
            Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id: parent,
                depth: 1,
                agent_path: None,
                agent_nickname: None,
                agent_role: None,
            })),
            options,
        )
        .await
        .map(|(agent, _)| agent.thread_id)
}

async fn assert_publication_closed(
    harness: &AgentControlHarness,
    graph: &FaultingGraphStore,
    parent: ThreadId,
) {
    harness
        .control
        .runtime
        .request_shutdown()
        .wait()
        .await
        .expect("cleanup completes");
    let all = graph
        .list_thread_spawn_children(parent, /*status_filter*/ None)
        .await
        .expect("graph readable");
    assert_eq!(
        all.len(),
        1,
        "the store durably accepted the prepublication"
    );
    assert_thread_not_loaded(&harness.manager, all[0]).await;
    assert_eq!(
        graph
            .list_thread_spawn_children(parent, Some(ThreadSpawnEdgeStatus::Open))
            .await
            .expect("open graph"),
        Vec::<ThreadId>::new(),
        "rejected or cancelled spawn must close its committed edge",
    );
    assert_eq!(
        graph
            .list_thread_spawn_children(parent, Some(ThreadSpawnEdgeStatus::Closed))
            .await
            .expect("closed graph"),
        all,
    );
}

#[test_case::test_case(SpawnEdgeFailure::CancelledBeforeCommit, 0; "before_commit")]
#[test_case::test_case(SpawnEdgeFailure::CancelledBeforeAck, 1; "before_acknowledgement")]
#[tokio::test]
async fn cancelled_spawn_edge_publication_cleanup(
    failure: SpawnEdgeFailure,
    committed_children: usize,
) {
    let parent = ThreadId::new();
    let (harness, graph) = publication_harness(failure, PublicationHistory::Local, move |id| {
        assert_eq!(id, parent);
        ThreadId::new()
    })
    .await;
    let mut spawn = Box::pin(spawn_publication_child(
        &harness,
        parent,
        SpawnAgentOptions::default(),
    ));
    tokio::select! {
        biased;
        () = graph.held.cancelled() => {},
        result = &mut spawn => panic!("spawn returned while publication was held: {result:?}"),
    }
    assert_eq!(
        graph
            .list_thread_spawn_children(parent, /*status_filter*/ None)
            .await
            .expect("graph before cancellation")
            .len(),
        committed_children
    );
    drop(spawn);
    // Dropping a directly-awaited store future cancels this token synchronously.
    // Keeping only the child ID in the guard cannot satisfy this ownership check.
    assert!(
        !graph.cancelled.is_cancelled(),
        "caller cancellation must retain the submitted write"
    );
    // Paused time advances only after runnable cleanup has been polled. No real
    // storage operation is pending while the graph-store future is held.
    tokio::time::pause();
    let early_close = timeout(Duration::from_secs(1), graph.close_attempted.cancelled()).await;
    tokio::time::resume();
    assert!(early_close.is_err(), "Closed must wait for Open");
    graph.release.cancel();
    assert_publication_closed(&harness, &graph, parent).await;
}

#[derive(Debug)]
struct SpawnSpanExporter(tokio::sync::mpsc::UnboundedSender<Vec<SpanData>>);

impl SpanExporter for SpawnSpanExporter {
    async fn export(&self, batch: Vec<SpanData>) -> OTelSdkResult {
        let _ = self.0.send(batch);
        Ok(())
    }
}

#[test_case::test_case(PublicationHistory::Local; "paginated_history")]
#[test_case::test_case(PublicationHistory::InMemory; "span_timing")]
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn failed_spawn_edge_publication_cleanup(history: PublicationHistory) {
    let (harness, graph) = publication_harness(SpawnEdgeFailure::ErrorAfterCommit, history, |_| {
        ThreadId::new()
    })
    .await;
    let (parent, thread) = match history {
        PublicationHistory::Local => harness.start_paginated_thread().await,
        PublicationHistory::InMemory => harness.start_thread().await,
    };
    let call_id = "fork-publication";
    let turn = thread.session.new_default_turn().await;
    thread
        .session
        .record_conversation_items(
            turn.as_ref(),
            turn.model_info(),
            &[spawn_agent_call(call_id)],
        )
        .await;

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let provider = SdkTracerProvider::builder()
        .with_simple_exporter(SpawnSpanExporter(tx))
        .build();
    let subscriber = tracing_subscriber::registry()
        .with(tracing_opentelemetry::layer().with_tracer(provider.tracer("spawn-publication")));
    // The test driver owns the subscriber. The separate Tokio worker must receive it from Core.
    let guard = tracing::subscriber::set_default(subscriber);
    // Keep parallel tests from caching disabled interest when a callsite is first registered.
    let _parallel_dispatch = tracing::Dispatch::new(
        tracing_subscriber::registry().with(tracing_subscriber::filter::LevelFilter::OFF),
    );
    let error = spawn_publication_child(
        &harness,
        parent,
        SpawnAgentOptions {
            fork_mode: Some(SpawnAgentForkMode::FullHistory),
            fork_parent_spawn_call_id: Some(call_id.to_string()),
            ..Default::default()
        },
    )
    .instrument(tracing::info_span!("test_spawn_publication"))
    .await
    .expect_err("lost commit acknowledgement rejects spawn");
    assert_eq!(
        error.to_string(),
        "Fatal error: failed to persist spawned agent relationship"
    );
    assert_publication_closed(&harness, &graph, parent).await;

    // SQLite workers may keep spans alive after acknowledging a write. Once this
    // scope and all workers release the tracer, the export channel closes.
    drop(guard);
    drop(provider);
    let mut spans = Vec::new();
    timeout(Duration::from_secs(10), async {
        while let Some(batch) = rx.recv().await {
            spans.extend(batch);
        }
    })
    .await
    .expect("spawn tracer should be released");
    let span = |name| spans.iter().find(|span| span.name == name).expect(name);
    let caller = span("test_spawn_publication");
    let fork = span("agent.spawn.prepare_forked_history");
    let upsert = span("agent.spawn.upsert_thread_spawn_edge");
    let backend = span("test_agent_graph_store_upsert");
    for (child, parent) in [(fork, caller), (upsert, caller), (backend, upsert)] {
        assert_eq!(child.parent_span_id, parent.span_context.span_id());
        assert_eq!(
            child.span_context.trace_id(),
            parent.span_context.trace_id()
        );
    }
    // A paginated history reader can retain the fork span after preparation returns.
    // Check its end time with in-memory history and the same SQLite graph write.
    match history {
        PublicationHistory::Local => assert!(fork.start_time <= upsert.start_time),
        PublicationHistory::InMemory => assert!(fork.end_time <= upsert.start_time),
    }
}

#[test_case::test_case(SkippedPublication::Ephemeral; "ephemeral")]
#[test_case::test_case(SkippedPublication::NoParent; "no_parent")]
#[tokio::test]
async fn failed_spawn_without_publication_does_not_close_graph(skipped: SkippedPublication) {
    let (mut harness, graph) = publication_harness(
        SpawnEdgeFailure::ErrorAfterCommit,
        PublicationHistory::Local,
        |_| ThreadId::new(),
    )
    .await;
    let parent = ThreadId::new();
    let source = match skipped {
        SkippedPublication::Ephemeral => {
            harness.config.ephemeral = true;
            Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id: parent,
                depth: 1,
                agent_path: None,
                agent_nickname: None,
                agent_role: None,
            }))
        }
        SkippedPublication::NoParent => None,
    };
    let state = harness.control.runtime.upgrade().expect("live manager");
    let spawn =
        harness
            .control
            .spawn_agent(harness.config.clone(), text_input("child task"), source);
    tokio::pin!(spawn);
    let shutdown = {
        let _threads = state.threads.write().await;
        assert!(
            spawn
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
        harness.control.runtime.request_shutdown()
    };
    assert_eq!(
        CodexErrKind::from(&spawn.await.expect_err("child startup rejects shutdown")),
        CodexErrKind::InvalidRequest,
    );
    shutdown
        .wait()
        .await
        .expect("cleanup completes without graph errors");
    assert!(!graph.started.is_cancelled(), "no Open write was issued");
    assert!(
        !graph.close_attempted.is_cancelled(),
        "skipped publication needs no Closed write"
    );
    assert_eq!(
        graph
            .list_thread_spawn_children(parent, /*status_filter*/ None)
            .await
            .expect("graph readable"),
        Vec::<ThreadId>::new()
    );
}

#[tokio::test]
async fn repeated_child_id_preserves_existing_thread_and_graph() {
    let (harness, graph) = publication_harness(
        SpawnEdgeFailure::ErrorAfterCommit,
        PublicationHistory::Local,
        |parent| parent, // Reuse the parent's ID to force a collision.
    )
    .await;
    let (parent, existing_thread) = harness.start_thread().await;
    let children_before = graph
        .list_thread_spawn_children(parent, /*status_filter*/ None)
        .await
        .expect("initial graph");
    let error = spawn_publication_child(&harness, parent, SpawnAgentOptions::default())
        .await
        .expect_err("loaded IDs are rejected");
    assert_eq!(
        (error.agent_context(), CodexErrKind::from(&error)),
        (
            Some(AgentErrorContext::ChildStartup),
            CodexErrKind::InvalidRequest
        ),
    );
    assert!(Arc::ptr_eq(
        &existing_thread,
        &harness
            .manager
            .get_thread(parent)
            .await
            .expect("existing thread survives")
    ));
    assert!(
        !graph.started.is_cancelled(),
        "duplicate ID must be rejected before publication"
    );
    assert!(
        !graph.close_attempted.is_cancelled(),
        "existing thread is not provisional cleanup"
    );
    assert_eq!(
        graph
            .list_thread_spawn_children(parent, /*status_filter*/ None)
            .await
            .expect("graph after rejection"),
        children_before
    );
    existing_thread
        .shutdown_and_wait()
        .await
        .expect("stop existing thread");
}
