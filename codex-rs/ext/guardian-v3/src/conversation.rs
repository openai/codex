//! Each retained or forked conversation binds its own board tools to an isolated reviewer thread.
use std::sync::Arc;

use crate::LiveRetrievalBinding;
use crate::inbox::ActorInbox;
use crate::persistent::PostRecipient;
use crate::persistent::Replies;
use codex_analytics::GuardianReviewSessionKind;
use codex_core::CodexThread;
use codex_core::ThreadManager;
use codex_core::config::Config;
use codex_core::guardian_review::GuardianReviewSession;
use codex_core::guardian_review::OptionalReviewInputs;
use codex_core::guardian_review::PreparedGuardianContext;
use codex_extension_api::ExtensionRegistryBuilder;
use codex_extension_api::IsolatedSessionExtensions;
use codex_extension_api::SessionIsolation;
use codex_extension_api::ToolName;
use codex_extension_api::ToolPolicy;
use codex_guardian_context::effective_input_token_limit;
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
    // In-flight persistent reviews retain the old thread if configuration changes.
    pub(super) stop: Arc<DropGuard>,
    pub(super) inbox: Arc<ActorInbox>,
    pub(super) delivered: usize,
    policy: TruncationPolicy,
    window: usize,
    pub(super) runtime: Arc<GuardianReviewSession>,
}

impl Conversation {
    pub(super) async fn read_inbox(
        &self,
        actor: ThreadId,
        board: &dyn AgentMessageBoard,
        through: usize,
    ) -> anyhow::Result<OptionalReviewInputs> {
        if self.delivered >= through {
            return Ok(OptionalReviewInputs::default());
        }
        self.inbox
            .read_posts(
                actor,
                board,
                self.delivered..through,
                self.policy,
                self.window,
            )
            .await
    }

    pub(super) async fn start(
        manager: &Arc<ThreadManager>,
        prepared: &PreparedGuardianContext,
        owner: &crate::ActorReviewer,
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
        let persistent = owner.is_persistent();
        if persistent {
            // Native mail retains the recipient's settings, including its environments.
            for environment in options.environments.iter_mut().flatten() {
                codex_guardian_reviewer::restrict_reviewer_environment(&mut environment.config);
            }
            options
                .config
                .features
                .enable(codex_features::Feature::DeferMailboxPreemption)?;
            options
                .thread_extension_init
                .insert(Replies::new(&binding.path, stop.clone())?);
        }
        options
            .thread_extension_init
            .insert(IsolatedSessionExtensions(Arc::new(registry.build())));
        // Code Mode dispatches nested calls through the same reviewer tool policy.
        let allowed = LiveRetrievalBinding::tool_names()
            .chain(persistent.then(Replies::name))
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
        let stop_guard = stop.clone().drop_guard();
        let until = stop.clone();
        let reset = prepared.history_reset.clone();
        let settings = options.config.to_models_manager_config();
        let spawned = manager
            .start_thread_until(
                options,
                async move {
                    tokio::select! {
                        _ = until.cancelled() => (),
                        _ = reset.cancelled() => until.cancel(),
                    }
                },
                &owner.lifetime.tasks,
            )
            .await?;
        let model = spawned
            .thread
            .model_info(&spawned.session_configured.model, &settings)
            .await;
        let window = effective_input_token_limit(&model, settings.model_context_window);
        let policy = crate::delivery::post_policy(model.truncation_policy.into(), window);
        let runtime = prepared
            .bind_thread(&spawned.thread, key, state, stop)
            .await;
        if let Some(replies) = spawned.thread.thread_extension_data().get::<Replies>() {
            inbox.bind_recipient(PostRecipient {
                thread: Arc::downgrade(&spawned.thread),
                policy,
            })?;
            owner
                .lifetime
                .tasks
                .spawn(replies.observe(spawned.thread.clone()));
        }
        Ok(Self {
            kind,
            thread: spawned.thread,
            stop: Arc::new(stop_guard),
            delivered: 0,
            inbox,
            policy,
            window,
            runtime: Arc::new(runtime),
        })
    }
}
