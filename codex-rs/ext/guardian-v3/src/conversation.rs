//! Each retained or forked conversation binds its own board tools to an isolated reviewer thread.
use std::sync::Arc;

use crate::LiveRetrievalBinding;
use crate::inbox::ActorInbox;
use codex_analytics::GuardianReviewSessionKind;
use codex_core::CodexThread;
use codex_core::ThreadManager;
use codex_core::config::Config;
use codex_core::guardian_review::GuardianReviewSession;
use codex_core::guardian_review::PreparedGuardianContext;
use codex_extension_api::ExtensionRegistryBuilder;
use codex_extension_api::IsolatedSessionExtensions;
use codex_extension_api::SessionIsolation;
use codex_extension_api::ToolName;
use codex_extension_api::ToolPolicy;
use codex_guardian_reviewer::ReviewerTasks;
use codex_history::InitialHistory;
use codex_message_board::AgentMessageBoard;
use codex_protocol::ThreadId;
use codex_protocol::protocol::InternalSessionSource;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::TruncationPolicy;
use tokio_util::sync::CancellationToken;
use tokio_util::sync::DropGuard;

pub(super) struct Conversation {
    // A prewarmed thread is still new until its first reusable review.
    pub(super) kind: GuardianReviewSessionKind,
    pub(super) thread: Arc<CodexThread>,
    _stop: DropGuard,
    pub(super) inbox: Arc<ActorInbox>,
    pub(super) delivered: usize,
    policy: TruncationPolicy,
    pub(super) runtime: Arc<GuardianReviewSession>,
}

impl Conversation {
    pub(super) async fn deliver(
        &mut self,
        actor: ThreadId,
        board: &dyn AgentMessageBoard,
    ) -> anyhow::Result<()> {
        self.deliver_through(actor, board, self.inbox.len()).await
    }

    /// Keep each conversation's progress independent, even when reading the same posts.
    pub(super) async fn deliver_through(
        &mut self,
        actor: ThreadId,
        board: &dyn AgentMessageBoard,
        through: usize,
    ) -> anyhow::Result<()> {
        if self.delivered >= through {
            return Ok(());
        }
        let thread = &self.thread;
        self.inbox
            .deliver(
                actor,
                board,
                &mut self.delivered,
                through,
                self.policy,
                |items| async move { Ok(thread.inject_response_items(items).await?) },
            )
            .await
    }

    pub(super) async fn start(
        manager: &Arc<ThreadManager>,
        prepared: &PreparedGuardianContext,
        owner: &ReviewerTasks,
        binding: LiveRetrievalBinding,
        stop: CancellationToken,
        shadow: bool,
        fork_history: Option<InitialHistory>,
    ) -> anyhow::Result<Self> {
        let key = prepared.reuse_key(/*previous*/ None);
        let kind = if fork_history.is_some() {
            GuardianReviewSessionKind::EphemeralForked
        } else {
            GuardianReviewSessionKind::TrunkNew
        };
        let (mut options, state) = prepared.thread_options(kind, /*snapshot*/ None).await;
        if shadow || fork_history.is_some() {
            options.config.ephemeral = true;
        }
        if shadow {
            options.config.feedback_enabled = false;
            options
                .thread_extension_init
                .insert(codex_core::guardian_review::ShadowReviewSession);
        }
        options.initial_history = fork_history.unwrap_or(InitialHistory::New);
        let mut registry = ExtensionRegistryBuilder::<Config>::default();
        crate::install_retrieval_tools(&mut registry);
        options
            .thread_extension_init
            .insert(IsolatedSessionExtensions(Arc::new(registry.build())));
        // Code Mode dispatches nested calls through the same reviewer tool policy.
        let allowed = LiveRetrievalBinding::tool_names()
            .chain(["exec", "wait", "environment_info"].map(ToolName::plain))
            .collect();
        options.thread_source = Some(codex_protocol::protocol::ThreadSource::GuardianReview);
        options.client_mcp_extensions = Default::default();
        options.session_source = Some(SessionSource::Internal(InternalSessionSource::Guardian));
        options
            .thread_extension_init
            .insert(SessionIsolation::Isolated);
        let inbox = Arc::clone(&binding.inbox);
        options.thread_extension_init.insert(binding);
        options.thread_extension_init.insert(ToolPolicy {
            allowed_tools: Some(allowed),
            ..Default::default()
        });
        options
            .thread_extension_init
            .insert(codex_core::guardian_review::reviewer_headers(
                &options.config,
            ));
        let stop_guard = stop.clone().drop_guard();
        let until = stop.clone();
        let reset = prepared.history_reset.clone();
        let spawned = manager
            .start_thread_until(
                options,
                async move {
                    tokio::select! {
                        _ = until.cancelled() => (),
                        _ = reset.cancelled() => until.cancel(),
                    }
                },
                &owner.tasks,
            )
            .await?;
        let policy = spawned
            .thread
            .selected_model_info()
            .await
            .truncation_policy
            .into();
        let runtime = prepared
            .bind_thread(&spawned.thread, key, state, stop)
            .await;
        Ok(Self {
            kind,
            thread: spawned.thread,
            _stop: stop_guard,
            delivered: 0,
            inbox,
            policy,
            runtime: Arc::new(runtime),
        })
    }
}
