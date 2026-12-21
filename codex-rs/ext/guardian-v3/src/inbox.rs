//! Resolve subscribers once per original. Dedicated reviewers retain post IDs for
//! replay. Persistent reviewers receive live posts through Core's agent queue.

use crate::EvidenceCursor;
use crate::EvidenceId;
use crate::EvidenceSnapshot;
use crate::GUARDIAN_BOARD_NAMESPACE;
use crate::delivery::evidence_item;
use crate::housekeeper::BatchInterruption;
use crate::persistent::PostRecipient;
use anyhow::ensure;
use codex_core::guardian_review::OptionalReviewInputs;
use codex_core::guardian_review::review_input_tokens;
use codex_guardian_reviewer::ReviewDeadline;
use codex_guardian_reviewer::run_before_review_deadline;
use codex_message_board::AgentMessageBoard;
use codex_message_board::AppendRequest;
use codex_message_board::Page;
use codex_message_board::PageRequest;
use codex_message_board::SubscriptionChange;
use codex_protocol::ThreadId;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::protocol::TruncationPolicy;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::sync::Weak;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

type Subscribers = HashMap<String, HashMap<Uuid, Weak<ActorInbox>>>;

// A retry of an already committed channel post must not notify later subscribers.
// Only the current original can be retried by the serial housekeeper.
#[derive(Default)]
struct PublishedPosts {
    original: Option<EvidenceId>,
    post_ids: HashSet<Uuid>,
}

/// Routes one root's posts to live reviewers, indexed by channel and inbox identity.
pub struct LiveDelivery {
    pub(super) root: ThreadId,
    // The sole housekeeper advances this after publishing. Resumed intake starts here.
    routed: Mutex<EvidenceCursor>,
    subscribers: Mutex<Subscribers>,
    // Keep membership changes from landing between an append and inbox delivery.
    posting: RwLock<PublishedPosts>,
}

impl LiveDelivery {
    /// Start delivery at the beginning of a fresh root's history.
    pub fn new(root: ThreadId) -> Self {
        Self::from_cursor(EvidenceCursor::start(root))
    }

    /// Initialize a tree at the intake position selected on its first activation.
    pub fn from_cursor(cursor: EvidenceCursor) -> Self {
        Self {
            root: cursor.thread_id(),
            routed: Mutex::new(cursor),
            subscribers: Mutex::default(),
            posting: RwLock::default(),
        }
    }

    pub(super) fn cursor(&self) -> EvidenceCursor {
        self.routed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(super) fn acknowledge(
        &self,
        snapshot: &EvidenceSnapshot,
        count: usize,
    ) -> anyhow::Result<()> {
        self.routed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .acknowledge(snapshot, count)
    }

    pub(super) fn register(self: &Arc<Self>, actor: ThreadId) -> Arc<ActorInbox> {
        Arc::new(ActorInbox {
            id: Uuid::now_v7(),
            delivery: Arc::clone(self),
            actor,
            post_count: Default::default(),
            state: Mutex::new(Some(InboxState::default())),
        })
    }

    fn subscribers(&self) -> MutexGuard<'_, Subscribers> {
        self.subscribers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "serialize each append and inbox delivery with subscription changes"
    )]
    pub(super) async fn append(
        &self,
        board: &dyn AgentMessageBoard,
        request: AppendRequest,
        id: EvidenceId,
        deadline: ReviewDeadline,
        cancellation: &CancellationToken,
    ) -> anyhow::Result<()> {
        let mut published =
            run_before_review_deadline(deadline, Some(cancellation), self.posting.write())
                .await
                .map_err(BatchInterruption::during("waiting to append evidence"))?;
        crate::housekeeper::check_active(deadline, cancellation)?;
        // Finish the accepted write and delivery even during shutdown.
        let post = board.append(self.root, request).await?;
        if published.original != Some(id) {
            published.original = Some(id);
            published.post_ids.clear();
        }
        if published.post_ids.contains(&post.message_id) {
            return Ok(());
        }
        // Release the subscriber lock before touching inboxes. Dropping the last
        // reference to an inbox can unregister it from the same index.
        let inboxes: Vec<_> = self
            .subscribers()
            .get(&post.channel_name)
            .into_iter()
            .flat_map(HashMap::values)
            .filter_map(Weak::upgrade)
            .collect();
        let mut recipients = Vec::new();
        for inbox in inboxes {
            if let Some(recipient) = inbox.record_post(id, post.message_id)? {
                recipients.push((inbox.actor, recipient));
            }
        }
        published.post_ids.insert(post.message_id);
        // Let subscriptions change while we read and submit posts for each recipient.
        drop(published);
        for (actor, recipient) in recipients {
            if recipient
                .send(board, actor, id.ordinal, &post)
                .await
                .is_err()
            {
                tracing::warn!(%actor, "Guardian shadow post delivery failed");
            }
        }
        Ok(())
    }
}

pub(super) struct ActorInbox {
    id: Uuid,
    pub(super) delivery: Arc<LiveDelivery>,
    pub(super) actor: ThreadId,
    pub(super) post_count: Arc<AtomicU64>,
    // None once the owning ActorReviewer has shut down.
    state: Mutex<Option<InboxState>>,
}

#[derive(Default)]
struct InboxState {
    channels: BTreeSet<String>,
    posts: Vec<(u64, Uuid)>,
    last_original: Option<u64>,
    recipient: Option<PostRecipient>,
}

impl Drop for ActorInbox {
    fn drop(&mut self) {
        self.close();
    }
}

fn unsubscribe(subscribers: &mut Subscribers, channel: &str, id: Uuid) {
    if let Some(members) = subscribers.get_mut(channel) {
        members.remove(&id);
        if members.is_empty() {
            subscribers.remove(channel);
        }
    }
}

impl ActorInbox {
    fn state(&self) -> MutexGuard<'_, Option<InboxState>> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn bind_recipient(&self, recipient: PostRecipient) -> CodexResult<()> {
        let mut state = self.state();
        let state = state.as_mut().ok_or(CodexErr::ThreadNotFound(self.actor))?;
        state.recipient = Some(recipient);
        Ok(())
    }

    fn record_post(&self, id: EvidenceId, post: Uuid) -> anyhow::Result<Option<PostRecipient>> {
        let mut state = self.state();
        let Some(state) = state.as_mut() else {
            return Ok(None);
        };
        if let Some(last) = state.last_original {
            // Another subscribed channel may already have delivered this original.
            if last == id.ordinal {
                return Ok(None);
            }
            ensure!(
                last < id.ordinal,
                "Guardian inbox received evidence out of source order"
            );
        }
        state.last_original = Some(id.ordinal);
        self.post_count.fetch_add(1, Ordering::Relaxed);
        if state.recipient.is_none() {
            state.posts.push((id.ordinal, post));
        }
        Ok(state.recipient.clone())
    }

    pub(super) fn close(&self) {
        let Some(state) = self.state().take() else {
            return;
        };
        let mut subscribers = self.delivery.subscribers();
        for channel in state.channels {
            unsubscribe(&mut subscribers, &channel, self.id);
        }
    }

    /// Capture subscriptions and the end of the append-only post list together.
    pub(super) fn subscriptions_and_len(&self) -> CodexResult<(BTreeSet<String>, usize)> {
        let state = self.state();
        let state = state.as_ref().ok_or(CodexErr::ThreadNotFound(self.actor))?;
        Ok((state.channels.clone(), state.posts.len()))
    }

    pub(super) fn subscribed_channels(&self, page: &PageRequest) -> CodexResult<Page<String>> {
        let state = self.state();
        let state = state.as_ref().ok_or(CodexErr::ThreadNotFound(self.actor))?;
        codex_message_board::paginate(page, state.channels.iter().cloned())
    }

    /// Returns whether this call started delivery for a new channel.
    pub(super) async fn set_subscription(
        self: &Arc<Self>,
        channel: String,
        change: SubscriptionChange,
    ) -> CodexResult<bool> {
        if change == SubscriptionChange::Subscribe {
            codex_message_board::validate_channel(&channel)?;
        }
        let _guard = self.delivery.posting.read().await;
        let mut state = self.state();
        let state = state.as_mut().ok_or(CodexErr::ThreadNotFound(self.actor))?;
        let mut subscribers = self.delivery.subscribers();
        match change {
            SubscriptionChange::Subscribe => {
                if !state.channels.insert(channel.clone()) {
                    return Ok(false);
                }
                subscribers
                    .entry(channel)
                    .or_default()
                    .insert(self.id, Arc::downgrade(self));
                Ok(true)
            }
            SubscriptionChange::Unsubscribe => {
                state.channels.remove(&channel);
                unsubscribe(&mut subscribers, &channel, self.id);
                Ok(false)
            }
        }
    }

    #[cfg(test)]
    pub(super) fn queued_posts(&self) -> Vec<(u64, Uuid)> {
        self.state()
            .as_ref()
            .map(|state| state.posts.clone())
            .unwrap_or_default()
    }

    pub(super) fn len(&self) -> usize {
        self.state().as_ref().map_or(0, |state| state.posts.len())
    }

    /// Read a finite range. The reservation advances its cursor only after input admission.
    pub(super) async fn read_posts(
        &self,
        actor: ThreadId,
        board: &dyn AgentMessageBoard,
        range: std::ops::Range<usize>,
        policy: TruncationPolicy,
        window: usize,
    ) -> anyhow::Result<OptionalReviewInputs> {
        ensure!(
            actor == self.actor
                && board.identity() == self.delivery.root.into()
                && board.storage_namespace() == Some(GUARDIAN_BOARD_NAMESPACE),
            "Guardian inbox opened with the wrong board or caller"
        );
        ensure!(
            range.start <= range.end && range.end <= self.len(),
            "invalid Guardian inbox cursor"
        );
        // Bound reads by the full window. Guardian budgets the action and history later.
        let mut remaining = window;
        let mut inputs = OptionalReviewInputs::default();
        let page_size = PageRequest::default().limit.get() as usize;
        for start in (range.start..range.end).step_by(page_size) {
            let end = range.end.min(start.saturating_add(page_size));
            let positions = self
                .state()
                .as_ref()
                .ok_or(CodexErr::ThreadNotFound(self.actor))?
                .posts[start..end]
                .to_vec();
            let ids: Vec<_> = positions.iter().map(|(_, id)| *id).collect();
            let texts = board.read_post_texts_by_id(actor, &ids).await?;
            ensure!(
                texts.len() == positions.len(),
                "board returned an incomplete evidence page"
            );
            for ((ordinal, message_id), text) in positions.into_iter().zip(texts) {
                let item = evidence_item(ordinal, message_id, &text, policy)?;
                let cost = review_input_tokens(&item);
                if cost > remaining {
                    inputs.has_more = true;
                    return Ok(inputs);
                }
                remaining -= cost;
                inputs.items.push(item);
            }
        }
        Ok(inputs)
    }
}
