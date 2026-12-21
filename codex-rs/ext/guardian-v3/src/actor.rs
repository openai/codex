//! One reusable conversation per actor. Overlapping reviews inherit pre-action
//! history and subscriptions by default. Persistent shadows share one thread instead.
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::PoisonError;
use std::sync::Weak;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use anyhow::Context;
use codex_analytics::GuardianReviewSessionKind;
use codex_core::CodexThread;
use codex_core::ThreadManager;
use codex_core::guardian_review::AttachedReviewer;
use codex_core::guardian_review::GuardianReviewSession;
use codex_core::guardian_review::OptionalReviewInputs;
use codex_core::guardian_review::PreparedAssessment;
use codex_core::guardian_review::PreparedGuardianContext;
use codex_core::guardian_review::ReviewPreparationError;
use codex_core::guardian_review::ReviewRetrieval;
use codex_core::guardian_review::prepare_review_prewarm;
use codex_guardian_reviewer::GuardianReviewForkSnapshot;
use codex_guardian_reviewer::ReviewerTasks;
use codex_guardian_reviewer::SessionDisposition;
use codex_message_board::AgentMessageBoard;
use codex_protocol::AgentPath;
use codex_protocol::ThreadId;
use tokio::sync::Mutex;
use tokio::sync::OwnedMutexGuard;
use tokio_util::sync::CancellationToken;

use crate::LiveRetrievalBinding;
use crate::conversation::Conversation;
use crate::host::RootWorker;
use crate::host::TreeDelivery;

#[cfg(test)]
#[path = "actor_tests.rs"]
mod tests;

pub struct ActorReviewer {
    manager: Weak<ThreadManager>,
    root: ThreadId,
    actor: ThreadId,
    path: AgentPath,
    retrieval: ReviewRetrieval,
    // Share the inbox counter without locking delivery or retaining the board.
    post_count: OnceLock<Arc<AtomicU64>>,
    // Release the tree on actor shutdown, even if a pending request still holds this reviewer.
    delivery: std::sync::Mutex<Option<ActorDelivery>>,
    slot: Arc<Mutex<Option<Conversation>>>,
    // Serialize selection and main preparation only. The reservation owns the
    // checkpoint, so cancellation also releases it without an async cleanup.
    active: Mutex<Weak<ForkPoint>>,
    pub(super) lifetime: ReviewerTasks,
}

#[derive(Clone)]
struct ForkPoint {
    runtime: Arc<GuardianReviewSession>,
    snapshot: Option<Arc<GuardianReviewForkSnapshot>>,
    // Number of posts already included in this history.
    delivered: usize,
}

struct ActorDelivery {
    tree: Arc<TreeDelivery>,
    binding: Option<LiveRetrievalBinding>,
}

pub(super) enum Shutdown {
    ThreadStop,
    ShadowRetirement,
}

pub struct PreparedReviewer {
    unread: OptionalReviewInputs,
    conversation: Conversation,
    has_prior_review_context: bool,
    main: Option<MainReservation>,
}

struct MainReservation {
    _checkpoint: Arc<ForkPoint>,
    slot: OwnedMutexGuard<Option<Conversation>>,
}

impl PreparedReviewer {
    pub fn thread_id(&self) -> ThreadId {
        self.conversation.thread.startup_metadata().thread_id
    }

    pub fn finish(mut self, disposition: SessionDisposition, included: usize) {
        if let Some(mut main) = self.main
            && disposition == SessionDisposition::Reusable
            && !self.conversation.thread.has_shutdown_status()
        {
            self.conversation.delivered += included;
            self.conversation.kind = GuardianReviewSessionKind::TrunkReused;
            *main.slot = Some(self.conversation);
        }
    }
}

impl ActorReviewer {
    pub(super) fn is_persistent(&self) -> bool {
        matches!(self.retrieval, ReviewRetrieval::PersistentShadow(_))
    }

    pub(super) async fn shared_worker_for_feedback(&self) -> Option<Arc<RootWorker>> {
        let root = self.root_thread().await?;
        let worker = root.thread_extension_data().get::<RootWorker>()?;
        // A child can retain its cancelled reviewer until it joins a restarted shadow.
        (!self.lifetime.cancellation.is_cancelled()).then_some(worker)
    }

    pub(super) fn new(
        manager: Weak<ThreadManager>,
        root: ThreadId,
        actor: ThreadId,
        path: AgentPath,
        retrieval: ReviewRetrieval,
        tree: Arc<TreeDelivery>,
        cancellation: CancellationToken,
    ) -> Self {
        Self {
            manager,
            root,
            actor,
            path,
            retrieval,
            post_count: OnceLock::new(),
            delivery: std::sync::Mutex::new(Some(ActorDelivery {
                tree,
                binding: None,
            })),
            slot: Default::default(),
            active: Default::default(),
            lifetime: ReviewerTasks {
                cancellation,
                ..Default::default()
            },
        }
    }

    pub(super) async fn shutdown(&self, reason: Shutdown) {
        self.lifetime.cancellation.cancel();
        self.lifetime.tasks.close();
        self.lifetime.tasks.wait().await;
        match reason {
            Shutdown::ThreadStop => {
                if let Ok(mut slot) = self.slot.try_lock() {
                    slot.take();
                }
            }
            Shutdown::ShadowRetirement => {
                // A reservation outlives its tracked preparation. Wait in the background
                // so finish() cannot restore a retired board on a still-loaded child.
                self.slot.lock().await.take();
            }
        }
        let delivery = self
            .delivery
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(binding) = delivery.and_then(|delivery| delivery.binding) {
            binding.inbox.close();
        }
    }

    pub(super) fn binding(
        &self,
        board: Arc<dyn AgentMessageBoard>,
    ) -> Result<LiveRetrievalBinding, ReviewPreparationError> {
        let mut current = self.delivery.lock().unwrap_or_else(PoisonError::into_inner);
        let state = current.as_mut().ok_or(ReviewPreparationError::Cancelled)?;
        if let Some(binding) = &state.binding {
            return Ok(binding.clone());
        }
        let published = state
            .tree
            .board
            .get()
            .ok_or(ReviewPreparationError::EvidenceUnavailable)?;
        let binding =
            LiveRetrievalBinding::new(board, self.actor, self.path.clone(), &published.delivery)
                .map_err(|_| ReviewPreparationError::EvidenceUnavailable)?;
        self.post_count
            .get_or_init(|| Arc::clone(&binding.inbox.post_count));
        Ok(state.binding.insert(binding).clone())
    }

    /// Warm the root conversation without routing evidence or starting a review.
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "prewarm and the first review must share a single conversation startup"
    )]
    pub(super) fn schedule_root_prewarm(self: &Arc<Self>) {
        let actor = Arc::clone(self);
        self.lifetime.tasks.spawn(async move {
            let warm = async {
                let manager = actor.manager.upgrade().context("Guardian host stopped")?;
                let root = manager.get_thread(actor.actor).await?;
                let setup = prepare_review_prewarm(&root, actor.retrieval.clone()).await?;
                let worker = root.thread_extension_data().get::<RootWorker>()
                    .context("Guardian board unavailable")?;
                // A review may already own the slot or have left a reusable conversation.
                if let Ok(mut slot) = actor.slot.try_lock()
                    && slot.is_none()
                {
                    *slot = Some(actor.start(&manager, &setup, &worker).await?);
                }
                anyhow::Ok(())
            };
            if let Some(Err(_)) = actor.lifetime.cancellation.run_until_cancelled(warm).await {
                tracing::debug!(actor = %actor.actor, "Guardian prewarm failed; will start on demand");
            }
        });
    }

    async fn host_and_worker(
        &self,
    ) -> Result<(Arc<ThreadManager>, Arc<RootWorker>), ReviewPreparationError> {
        let manager = self
            .manager
            .upgrade()
            .ok_or(ReviewPreparationError::ReviewerUnavailable)?;
        let root = manager
            .get_thread(self.root)
            .await
            .map_err(|_| ReviewPreparationError::EvidenceUnavailable)?;
        let worker = root
            .thread_extension_data()
            .get::<RootWorker>()
            .ok_or(ReviewPreparationError::EvidenceUnavailable)?;
        Ok((manager, worker))
    }

    async fn start(
        &self,
        manager: &Arc<ThreadManager>,
        setup: &PreparedGuardianContext,
        worker: &RootWorker,
    ) -> Result<Conversation, ReviewPreparationError> {
        Conversation::start(
            manager,
            setup,
            self,
            self.binding(worker.reader.clone())?,
            worker.shadow,
            GuardianReviewSessionKind::TrunkNew,
            /*snapshot*/ None,
        )
        .await
        .map_err(|_| ReviewPreparationError::ReviewerUnavailable)
    }

    /// Hold the slot only for startup. Core owns message delivery once the thread exists.
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "only one actor may initialize the shared reviewer at a time"
    )]
    async fn persistent_session(
        &self,
        setup: &PreparedGuardianContext,
    ) -> Result<crate::persistent::PersistentSession, ReviewPreparationError> {
        let mut slot = self.slot.lock().await;
        let reuse = match slot.as_ref() {
            Some(c) if !c.thread.has_shutdown_status() => tokio::select! {
                biased;
                () = c.thread.wait_until_terminated() => false,
                compatible = setup.can_share_session(&c.runtime) => compatible,
            },
            _ => false,
        };
        if !reuse {
            let (manager, worker) = self.host_and_worker().await?;
            *slot = Some(self.start(&manager, setup, &worker).await?);
        }
        let conversation = slot
            .as_mut()
            .ok_or(ReviewPreparationError::ReviewerUnavailable)?;
        let session = crate::persistent::PersistentSession {
            thread: conversation.thread.clone(),
            _stop: Arc::clone(&conversation.stop),
            runtime: conversation.runtime.clone(),
            kind: conversation.kind,
            replies: conversation
                .thread
                .thread_extension_data()
                .get::<crate::persistent::Replies>()
                .ok_or(ReviewPreparationError::ReviewerUnavailable)?,
        };
        conversation.kind = GuardianReviewSessionKind::TrunkReused;
        Ok(session)
    }

    async fn fork(
        &self,
        manager: &Arc<ThreadManager>,
        setup: &PreparedGuardianContext,
        worker: &RootWorker,
        mut point: ForkPoint,
    ) -> Result<PreparedReviewer, ReviewPreparationError> {
        let (binding, through) = self
            .binding(worker.reader.clone())?
            .for_fork()
            .map_err(|_| ReviewPreparationError::EvidenceUnavailable)?;
        let compatible = setup.matches_session_configuration(&point.runtime);
        let (snapshot, delivered) = if compatible {
            (point.snapshot.take(), point.delivered)
        } else {
            // A fresh conversation replays the actor's inbox just like a replacement reviewer.
            (None, 0)
        };
        drop(point);
        let has_prior_review_context = snapshot.is_some();
        let mut conversation = Conversation::start(
            manager,
            setup,
            self,
            binding,
            worker.shadow,
            GuardianReviewSessionKind::EphemeralForked,
            snapshot.map(Arc::unwrap_or_clone),
        )
        .await
        .map_err(|_| ReviewPreparationError::ReviewerUnavailable)?;
        conversation.delivered = delivered;
        let unread = conversation
            .read_inbox(self.actor, worker.reader.as_ref(), through)
            .await
            .map_err(|_| ReviewPreparationError::DeliveryFailed)?;
        Ok(PreparedReviewer {
            unread,
            conversation,
            has_prior_review_context,
            main: None,
        })
    }

    /// A fork can start as soon as the main review has prepared its evidence.
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "serialize main reviewer preparation until its history and delivery cursor are ready"
    )]
    pub async fn reserve(
        &self,
        setup: &PreparedGuardianContext,
        cancel: &CancellationToken,
    ) -> Result<PreparedReviewer, ReviewPreparationError> {
        let _task = self.lifetime.tasks.token();
        let reserve = async {
            let (manager, worker) = self.host_and_worker().await?;
            let mut active = self.active.lock().await;
            // Cloning the contents lets the main reservation expire independently
            // of any forks that are still starting or running.
            let point = active.upgrade().as_deref().cloned();
            if let Some(point) = point {
                drop(active);
                return self.fork(&manager, setup, &worker, point).await;
            }
            let mut slot = self.slot.clone().lock_owned().await;
            let conversation = match slot.take() {
                Some(previous)
                    if !previous.thread.has_shutdown_status()
                        && setup.matches_session_configuration(&previous.runtime) =>
                {
                    previous
                }
                _ => self.start(&manager, setup, &worker).await?,
            };
            let unread = conversation
                .read_inbox(self.actor, worker.reader.as_ref(), conversation.inbox.len())
                .await
                .map_err(|_| ReviewPreparationError::DeliveryFailed)?;
            let has_prior_review_context =
                matches!(conversation.kind, GuardianReviewSessionKind::TrunkReused);
            let snapshot = if has_prior_review_context {
                Some(Arc::new(conversation.runtime.fork_snapshot().await))
            } else {
                None
            };
            let checkpoint = Arc::new(ForkPoint {
                runtime: Arc::clone(&conversation.runtime),
                snapshot,
                delivered: conversation.delivered,
            });
            *active = Arc::downgrade(&checkpoint);
            Ok(PreparedReviewer {
                unread,
                conversation,
                has_prior_review_context,
                main: Some(MainReservation {
                    slot,
                    _checkpoint: checkpoint,
                }),
            })
        };
        tokio::select! {
            biased;
            _ = self.lifetime.cancellation.cancelled() => Err(ReviewPreparationError::Cancelled),
            _ = setup.history_reset.cancelled() => Err(ReviewPreparationError::Cancelled),
            _ = cancel.cancelled() => Err(ReviewPreparationError::Cancelled),
            result = reserve => result,
        }
    }
}

impl AttachedReviewer for ActorReviewer {
    fn subscribed_post_count(&self) -> u64 {
        self.post_count
            .get()
            .map_or(0, |count| count.load(Ordering::Relaxed))
    }

    fn retrieval(&self) -> ReviewRetrieval {
        self.retrieval.clone()
    }

    fn root_thread(&self) -> codex_extension_api::ExtensionFuture<'_, Option<Arc<CodexThread>>> {
        Box::pin(async move {
            if self.actor == self.root {
                return None;
            }
            self.manager.upgrade()?.get_thread(self.root).await.ok()
        })
    }

    fn prepare<'a>(
        &'a self,
        setup: &'a PreparedGuardianContext,
        cancel: &'a CancellationToken,
    ) -> codex_extension_api::ExtensionFuture<
        'a,
        Result<Box<dyn PreparedAssessment>, ReviewPreparationError>,
    > {
        Box::pin(async move {
            if self.is_persistent() {
                return Ok(
                    Box::new(self.persistent_session(setup).await?) as Box<dyn PreparedAssessment>
                );
            }
            let reviewer = self.reserve(setup, cancel).await?;
            Ok(Box::new(reviewer) as Box<dyn PreparedAssessment>)
        })
    }
}

impl PreparedAssessment for PreparedReviewer {
    fn runtime(&self) -> &codex_core::guardian_review::GuardianReviewSession {
        &self.conversation.runtime
    }
    fn session_kind(&self) -> GuardianReviewSessionKind {
        self.conversation.kind
    }
    fn has_prior_review_context(&self) -> bool {
        self.has_prior_review_context
    }
    fn take_optional_inputs(&mut self) -> OptionalReviewInputs {
        std::mem::take(&mut self.unread)
    }
    fn finish(self: Box<Self>, disposition: SessionDisposition, included: usize) {
        PreparedReviewer::finish(*self, disposition, included);
    }
}
