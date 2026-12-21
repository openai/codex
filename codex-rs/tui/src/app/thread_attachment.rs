//! Prepare the live session or replay fallback before transferring the local thread view.

use super::*;
use crate::app_server_session::ResumeClaim;
use crate::app_server_session::ResumeLock;
use crate::app_server_session::ResumeModelSettings;
use crate::backend_id::BackendId;
use crate::backend_id::ThreadKey;
use crate::chatwidget::ReadOnlyThread;
use codex_app_server_protocol::Thread;
use codex_app_server_protocol::ThreadStatus;
use futures::future::BoxFuture;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Target {
    pub(crate) backend_id: BackendId,
    pub(super) parent: ThreadId,
    pub(crate) child: ThreadId,
}

impl Target {
    pub(super) fn key(self) -> ThreadKey {
        self.backend_id.thread(self.child)
    }
}

#[derive(Debug)]
pub(crate) enum PreparedAttachment {
    Live(Box<AppServerStartedThread>),
    ReplayOnly {
        thread: Box<Thread>,
        cwd: Option<codex_utils_path_uri::PathUri>,
        read_only: Option<ReadOnlyThread>,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SelectionMode {
    Live,
    Closed,
    ReplayOnly,
}

pub(super) struct Selection {
    pub(super) mode: SelectionMode,
    pub(super) reattaching: bool,
}

#[derive(Debug)]
pub(crate) struct Prepared {
    pub(super) result: Result<PreparedAttachment, String>,
    pub(super) metadata: crate::app_server_session::AttachmentMetadata,
    pub(super) close_check: Result<bool, String>,
}

/// A close identifies a thread, but multiple runtimes can have used that thread ID.
#[derive(Default, PartialEq, Eq)]
pub(super) enum CloseState {
    #[default]
    Open,
    Reported,
    Checking,
    Closed,
}

/// Live notifications received after an attachment request began. They take precedence
/// over the earlier thread snapshot when the subscription is installed.
#[derive(Default)]
pub(super) struct SubscriptionUpdates {
    pub(super) settings: Option<codex_app_server_protocol::ThreadSettings>,
    pub(super) name: Option<Option<String>>,
    pub(super) turn_changed: bool,
    pub(super) read_state_changed: bool,
    pub(super) close: CloseState,
}

/// Choose whether to replace a live channel or install into the one opened for this attachment.
pub(super) enum ChannelMode<'a> {
    ReplaceLive,
    Reuse(&'a SubscriptionUpdates),
}

/// Owns the input buffer and unsubscribe request for one attachment attempt.
pub(super) struct Incoming {
    pub(super) received: SubscriptionUpdates,
    pub(super) created_channel: bool,
    store: Arc<Mutex<ThreadEventStore>>,
    background: ResumeLock<bool>,
    foreground: ResumeLock,
    unsubscribe: BoxFuture<'static, Result<()>>,
}

impl Incoming {
    pub(super) async fn begin(
        app: &mut App,
        server: &mut AppServerSession,
        target: Target,
    ) -> Self {
        let created_channel = !app
            .threads
            .thread_event_channels
            .contains_key(&target.child);
        let channel = app.ensure_thread_channel(target.child);
        channel.backend_id = Some(target.backend_id);
        let store = channel.store.clone();
        {
            let mut events = store.lock().await;
            events.attachment_prefix = Some(events.buffer.len());
        }
        Self {
            received: SubscriptionUpdates::default(),
            created_channel,
            store,
            background: server.background_resumes.for_thread(target.child),
            foreground: server.resume_locks.for_thread(target.child),
            unsubscribe: Box::pin(server.thread_unsubscribe(target.child)),
        }
    }

    pub(super) fn uses_channel(&self, channel: &ThreadEventChannel) -> bool {
        Arc::ptr_eq(&channel.store, &self.store)
    }

    pub(super) fn owns_channel(
        &self,
        channel: Option<&ThreadEventChannel>,
        owner: BackendId,
    ) -> bool {
        channel
            .is_some_and(|channel| channel.backend_id == Some(owner) && self.uses_channel(channel))
    }

    /// Drop our provisional channel and return the release for an unclaimed live subscription.
    pub(super) async fn discard(
        self,
        app: &mut App,
        target: Target,
        subscribed: bool,
    ) -> Option<BoxFuture<'static, Result<()>>> {
        let child = target.child;
        let same_channel = self.owns_channel(
            app.threads.thread_event_channels.get(&child),
            target.backend_id,
        );
        self.store.lock().await.attachment_prefix = None;
        let claimed = app
            .threads
            .thread_event_channels
            .get(&child)
            .is_some_and(|channel| {
                channel
                    .backend_id
                    .is_none_or(|owner| owner == target.backend_id)
                    && (!self.uses_channel(channel)
                        || app.active_thread_id() == Some(child)
                        || (channel.attachment() == ThreadEventAttachment::Live
                            && (!self.created_channel
                                || app.threads.side_threads.contains_key(&child))))
            });
        let release = subscribed
            && !claimed
            && !app
                .threads
                .overview
                .dispatched_requests
                .contains_key(&child);
        if same_channel
            && self.created_channel
            && !claimed
            && !app.threads.side_threads.contains_key(&child)
        {
            // A later resume can replay the same still-pending approval after we give up this buffer.
            for request in self.store.lock().await.pending_replay_requests() {
                app.threads
                    .pending_app_server_requests
                    .resolve_notification(&child.to_string(), request.id());
            }
            app.threads.thread_event_channels.remove(&child);
        }
        if !release {
            return None;
        }
        Some(Box::pin(async move {
            let registered = self.background.lock_owned().await;
            if *registered {
                return Ok(());
            }
            // A failed worker may still hold our own saved-chat claim. Only a
            // separate foreground resume can take ownership during cleanup.
            let subscribed = self.foreground.lock_owned().await;
            if *subscribed == ResumeClaim::Foreground {
                return Ok(());
            }
            self.unsubscribe.await
        }))
    }
}

pub(super) async fn prepare_saved(
    mut view: AppServerSession,
    settings: &crate::local_settings::LocalSettings,
    config: &Config,
    child: ThreadId,
) -> Prepared {
    view.preparing_saved_chat = true;
    let result = async {
        let mode = match view.thread_read(child, /*include_turns*/ false).await {
            Ok(thread) if thread.status == ThreadStatus::NotLoaded => {
                ResumeModelSettings::PreserveSideConversation
            }
            Err(error) if App::is_terminal_thread_read_error(&error) => {
                return Err(error);
            }
            _ => ResumeModelSettings::PreserveExistingThread,
        };
        prepare(&mut view, settings, config, child, mode).await
    }
    .await
    .map_err(
        |err| match err.downcast_ref::<codex_app_server_client::TypedRequestError>() {
            Some(codex_app_server_client::TypedRequestError::Server { source, .. }) => {
                source.message.clone()
            }
            _ => err.to_string(),
        },
    );
    let metadata = view.take_attachment_metadata(child);
    Prepared {
        result,
        metadata,
        close_check: Ok(false),
    }
}

pub(super) async fn prepare(
    app_server: &mut AppServerSession,
    local_settings: &crate::local_settings::LocalSettings,
    config: &Config,
    thread_id: ThreadId,
    resume_settings: ResumeModelSettings,
) -> Result<PreparedAttachment> {
    let mut resume_config = config.clone();
    if resume_settings == ResumeModelSettings::PreserveSideConversation {
        resume_config.developer_instructions = Some(
            codex_context_fragments::SideConversationPolicy::Attached
                .instructions(resume_config.developer_instructions.as_deref()),
        );
    }
    match app_server
        .resume_thread(local_settings, resume_config, thread_id, resume_settings)
        .await
    {
        Ok(started) => Ok(PreparedAttachment::Live(Box::new(started))),
        // Once subscribed, a second unanchored read could overlap live events.
        Err(err) if app_server.attachment_subscribed == Some(true) => Err(err),
        Err(resume_err) => {
            tracing::warn!(
                thread_id = %thread_id,
                error = %resume_err,
                "failed to resume live thread for selection; falling back to thread/read"
            );
            let mut thread = app_server
                .thread_read(thread_id, /*include_turns*/ false)
                .await?;
            if thread.ephemeral {
                return Err(color_eyre::eyre::eyre!(
                    "Agent thread {thread_id} is not yet available for replay or live attach."
                ));
            }
            match app_server
                .hydrate_initial_thread_history(
                    &mut thread,
                    /*turn_cursor*/ None,
                    /*item_cursor*/ None,
                    Some(config),
                    Some(local_settings),
                    crate::app_server_session::HistoryHydrationScope::Initial,
                )
                .await
            {
                Ok(()) => {}
                Err(err) if App::can_fallback_from_include_turns_error(&err) => {}
                Err(err) => return Err(err),
            }
            if thread.turns.is_empty() {
                // A `thread/read` fallback without turns would create a blank local replay
                // channel with no live listener attached, which blocks later real re-attach.
                return Err(color_eyre::eyre::eyre!(
                    "Agent thread {thread_id} is not yet available for replay or live attach."
                ));
            }
            app_server
                .restore_saved_chat_title(config.codex_home.as_path(), thread_id, &mut thread)
                .await;
            let convention = app_server.path_convention();
            let cwd = match crate::app_server_session::decode_thread_cwd(&thread.cwd, convention) {
                Ok(cwd) => Some(cwd),
                Err(error) if convention.is_some() => return Err(error.into()),
                Err(_) => None,
            };
            Ok(PreparedAttachment::ReplayOnly {
                thread: Box::new(thread),
                cwd,
                read_only: super::archived_thread::read_only_reason(&resume_err, thread_id),
            })
        }
    }
}

impl App {
    /// Install the anchored snapshot before transferring either conversation's input and transcript.
    pub(super) async fn install_saved_chat(
        &mut self,
        tui: &mut tui::Tui,
        server: &mut AppServerSession,
        target: Target,
        attachment: PreparedAttachment,
        metadata: crate::app_server_session::AttachmentMetadata,
        updates: &SubscriptionUpdates,
    ) -> Result<()> {
        use crate::app_server_session::SideChatStorage;
        debug_assert_eq!(server.backend_id(), target.backend_id);
        let Target { parent, child, .. } = target;
        server.install_attachment_metadata(child, metadata, updates.read_state_changed);
        if updates.name.is_some() {
            server.side_chat_fork_names.remove(&child);
        }
        self.threads
            .side_threads
            .entry(child)
            .or_insert_with(|| side::SideThreadState {
                storage: SideChatStorage::Attached,
                ..side::SideThreadState::new(parent)
            });
        let is_closed = updates.close == CloseState::Closed
            || matches!(&attachment, PreparedAttachment::ReplayOnly { thread, .. } if thread.status == ThreadStatus::NotLoaded);
        let live = self
            .install_thread_attachment(server, child, attachment, ChannelMode::Reuse(updates))
            .await;
        if self.agents().get(&child).is_none() {
            self.upsert_agent_picker_thread(
                child, /*agent_nickname*/ None, /*agent_role*/ None, is_closed,
            );
            self.sync_agent_picker_thread(child);
        } else if is_closed {
            self.mark_agent_picker_thread_closed(child);
        }
        self.commit_thread_selection(
            tui,
            server,
            child,
            Selection {
                mode: if live {
                    SelectionMode::Live
                } else {
                    SelectionMode::ReplayOnly
                },
                reattaching: live,
            },
        )
        .await
    }
}
