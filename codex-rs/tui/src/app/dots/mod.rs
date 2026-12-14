//! Switch between native coding threads and the signed-in account's Dot rooms.
//! A room has its own composer and retained transcript but never submits an app-server turn.
mod account;
#[cfg(test)]
#[path = "automation_tests.rs"]
mod automation_tests;
mod directory;
#[cfg(test)]
#[path = "directory_tests.rs"]
mod directory_tests;
pub(super) use directory::Discovery;
mod history;
mod images;
mod links;
mod reactions;
mod replies;
mod reply_history;
mod sending;
mod sync;
use super::*;
use crate::chatwidget::ThreadInputState;
use crate::chatwidget::ThreadInputStateRestoreMode;
use crate::dot::Event;
use crate::dot::LoadedRoom;
use crate::dot::OpenOrigin;
use crate::dot::irc::DotMessageCell;
use crate::dot::irc::QuoteStyle;
use crate::dot::irc::ReplyLabel;
use crate::dot::irc::receipt;
use crate::dot::transport::Client;
use crate::dot::transport::LoginChanged;
use crate::dot::transport::Message;
use crate::dot::transport::Profile;
use crate::dot::transport::RoomUnavailable;
use crate::dot::transport::Snapshot;
use tokio_util::task::AbortOnDropHandle;
use uuid::Uuid;

#[derive(Default)]
pub(super) struct State {
    pub(super) directory: directory::Directory,
    primary_id: Option<String>,
    pub(super) memberships: HashMap<ThreadId, String>,
    pub(super) origin: Option<ThreadId>,
    room: Option<Room>,
    decoder: crate::dot::transport::PreviewDecoder,
    exchange_opener: Option<Box<Overlay>>,
    reaction_target: std::rc::Weak<crate::dot::reactions::Target>,
    pub(super) dismiss_press: bool,
    parked: HashMap<String, Room>,
    pub(super) saved_views: HashMap<ThreadId, crate::transcript_view::TranscriptBookmark>,
}

impl State {
    fn room_by_id(&self, id: &str) -> Option<&Room> {
        self.room
            .as_ref()
            .filter(|room| room.profile.id == id)
            .or_else(|| self.parked.get(id))
    }

    fn rooms_mut(&mut self) -> impl Iterator<Item = &mut Room> {
        self.room.iter_mut().chain(self.parked.values_mut())
    }

    fn room_for_generation(&mut self, generation: Uuid) -> Option<&mut Room> {
        self.rooms_mut().find(|room| room.generation == generation)
    }

    fn room_for_key(&mut self, key: &str) -> Option<&mut Room> {
        self.rooms_mut()
            .find(|room| room.profile.messaging_room_id == key)
    }
}

// A restarted subscription does not establish access to parked history.
#[derive(PartialEq, Eq)]
enum HistoryState {
    NeedsSnapshot(OpenOrigin),
    // The final login check can still return the user to the previous chat.
    AwaitingPresentation(OpenOrigin),
    Presented,
}

impl HistoryState {
    /// An interrupted open still belongs to its original caller, even when a
    /// settings change cancels the replacement request before it finishes.
    fn invalidate(&mut self) {
        let origin = match *self {
            Self::AwaitingPresentation(origin) | Self::NeedsSnapshot(origin) => origin,
            Self::Presented => OpenOrigin::Conversation,
        };
        *self = Self::NeedsSnapshot(origin);
    }
}

struct Room {
    history: HistoryState,
    previews: images::Previews,
    reactions: HashMap<String, reactions::Write>,
    // Current reader first, followed by the draft's thread if it has another root.
    reply_histories: Vec<reply_history::ReplyThreadHistory>,
    reply_target: Option<crate::dot::transport::ReplyTo>,
    reply_draft_source: Option<replies::DraftSource>,
    profile: Profile,
    client: Client,
    input: Option<ThreadInputState>,
    retry_draft: Option<crate::dot::RetryDraft>,
    bookmark: Option<crate::transcript_view::TranscriptBookmark>,
    generation: Uuid,
    links: links::TaskLinks,
    messages: Vec<Arc<Message>>,
    // Local echoes stay out of the server history used for paging and read cursors.
    pending_sends: Vec<sending::PendingSend>,
    sends: sending::SendQueue,
    sync: sync::RoomSync,
    viewer: String,
    before: Option<String>,
    paging: Option<AbortOnDropHandle<()>>,
    member: String,
    // Retry each unconfirmed send with its original idempotency token.
    retries: VecDeque<sending::Retry>,
}

impl Room {
    fn append_new_messages(&mut self, messages: impl IntoIterator<Item = Message>) {
        self.store_messages(messages, history::Window::OlderRoom);
        self.messages.sort_by_key(|message| message.created_at);
    }
}

impl App {
    pub(in crate::app) async fn cancel_dot_open(
        &mut self,
        tui: &mut tui::Tui,
        server: &mut AppServerSession,
        key: &KeyEvent,
    ) -> bool {
        let canceled = key.kind == KeyEventKind::Press
            && key.code == KeyCode::Esc
            && key.modifiers.is_empty()
            && self.overlay.is_none()
            && self.chat_widget.no_modal_or_popup_active()
            && self.chat_widget.opening_dot.take().is_some();
        if canceled
            && self.dot_needs_initial_history()
            && let Err(err) = Box::pin(self.leave_dot(tui, server, /*close*/ true)).await
        {
            self.chat_widget.add_error_message(err.to_string());
        }
        canceled
    }

    fn dot_needs_initial_history(&self) -> bool {
        self.threads.dots.room.as_ref().is_some_and(|room| {
            room.viewer.is_empty()
                && self.chat_widget.dot_room.as_ref() == Some(&room.profile.messaging_room_id)
        })
    }

    pub(in crate::app) fn sync_dot_footer(&mut self) {
        let mut hints = self.conversation_navigation_hints("close");
        if self.chat_widget.composer_is_empty() && self.latest_reaction_target().is_some() {
            hints = format!("{} · {hints}", crate::dot::reactions::LATEST_HINT);
        }
        let activity = self.threads.dots.room.as_ref().and_then(|room| {
            (self.chat_widget.dot_room.as_ref() == Some(&room.profile.messaging_room_id))
                .then_some(room.sync.activity)
                .flatten()
        });
        let label = activity
            .map(|activity| format!("Dot · {} · {hints}", activity.label()))
            .unwrap_or(hints);
        self.chat_widget
            .set_side_conversation_context_label(Some(label));
    }

    fn request_dot(
        &mut self,
        server: &AppServerSession,
        target: Option<String>,
        origin: OpenOrigin,
    ) {
        if !self.config.features.enabled(Feature::TuiDots) || self.chat_widget.opening_dot.is_some()
        {
            return;
        }
        if !matches!(
            self.app_server_target,
            AppServerTarget::Embedded | AppServerTarget::LocalDaemon { .. }
        ) {
            self.chat_widget
                .add_error_message("Dot conversations require a local Codex session.".into());
            return;
        }
        let source = self.current_displayed_thread_id();
        if source.is_none()
            && self.chat_widget.dot_room.is_none()
            && !matches!(self.app_server_target, AppServerTarget::LocalDaemon { .. })
        {
            self.chat_widget.add_info_message(
                "Wait for the coding thread to start, then use /dot.".into(),
                /*hint*/ None,
            );
            return;
        }
        let generation = Uuid::new_v4();
        let displayed = self.chat_widget.dot_room.clone();
        let display_name = self.threads.dots.directory.name(target.as_deref());
        let account = self
            .threads
            .dots
            .room
            .as_ref()
            .map(|room| room.client.clone());
        let cached = target
            .as_deref()
            .or(self.threads.dots.primary_id.as_deref())
            .and_then(|id| self.threads.dots.room_by_id(id))
            .map(|room| {
                (
                    room.profile.clone(),
                    room.messages.first().map(|message| message.created_at),
                    room.sync.offsets.clone(),
                    room.history == HistoryState::Presented
                        && room
                            .sync
                            .poll
                            .as_ref()
                            .is_some_and(|poll| !poll.is_finished()),
                )
            });
        let requested = target.clone();
        let config = self.config.clone();
        let handle = server.request_handle();
        let tx = self.app_event_tx.clone();
        let task = tokio::spawn(async move {
            let result = async {
                let client = Client::connect(&config, &handle).await?;
                if account.is_some_and(|old| !client.same_login(&old)) {
                    return Err(LoginChanged.into());
                }
                if let Some((profile, _, _, true)) = cached {
                    return Ok(Some(Box::new(LoadedRoom {
                        client,
                        profile,
                        initial: None,
                    })));
                }
                let profile = match requested {
                    Some(id) => client.resolve_named_dot(&id).await?,
                    None => {
                        let Some(profile) = client.primary().await? else {
                            return Ok(None);
                        };
                        profile
                    }
                };
                let (since, offsets) = cached
                    .filter(|(old, ..)| {
                        old.id == profile.id && old.messaging_room_id == profile.messaging_room_id
                    })
                    .map(|(_, since, offsets, _)| (since, offsets))
                    .unwrap_or_default();
                let subscription = crate::dot::live::Subscription::start(
                    client.clone(),
                    profile.messaging_room_id.clone(),
                    offsets,
                );
                let initial = Some((client.snapshot(&profile, since).await?, subscription));
                Ok(Some(Box::new(LoadedRoom {
                    client,
                    profile,
                    initial,
                })))
            }
            .await;
            tx.send(AppEvent::Dot(Event::Loaded(generation, result)));
        });
        self.chat_widget.opening_dot = Some(crate::dot::Opening {
            generation,
            target,
            source,
            displayed,
            display_name,
            origin,
            started_at: Instant::now(),
            _task: AbortOnDropHandle::new(task),
        });
    }

    fn dot_open_owns_dock(&self, origin: OpenOrigin) -> bool {
        matches!(origin, OpenOrigin::CommandCenter(id)
            if self.workspace_center_owns_input() && self.agents_overview.workspace.dock_id() == Some(id))
    }

    pub(super) async fn handle_dot(
        &mut self,
        tui: &mut tui::Tui,
        server: &mut AppServerSession,
        event: Event,
    ) -> Result<()> {
        match event {
            Event::IdentityChanged(id) => {
                self.forget_dot_login(tui, server, id).await?;
            }
            Event::Links(generation, job, links) => {
                if let Some(room) = self.threads.dots.room_for_generation(generation)
                    && room
                        .links
                        .job
                        .take_if(|(active, _)| *active == job)
                        .is_some()
                {
                    room.links
                        .resolved
                        .extend(links.into_iter().map(|link| (link.id, link)));
                    self.paint_dot_messages(tui, /*history_page*/ false);
                }
            }
            Event::Automations(generation, job, result) => {
                use crate::dot::transport::automation::Lookup;
                let Some(room) = self.threads.dots.room_for_generation(generation) else {
                    return Ok(());
                };
                let cache = &mut room.links.automations;
                if cache.job.take_if(|(active, _)| *active == job).is_none() {
                    return Ok(());
                }
                let (mut labels, mut definitive) = match result {
                    Lookup::Complete(labels) => (labels, true),
                    Lookup::Transient(labels) => (labels, false),
                };
                // A login can change after the worker queues its result.
                if let Err(error) = room.client.check_login().await {
                    if error.is::<LoginChanged>() {
                        return self.forget_dot_login(tui, server, generation).await;
                    }
                    labels.values_mut().for_each(|label| *label = None);
                    definitive = true;
                }
                if definitive && let Some(source) = &mut room.reply_draft_source {
                    source
                        .task
                        .take_if(|id| labels.get(id).is_some_and(Option::is_none));
                }
                cache.last_refresh = Some(Instant::now());
                if cache.labels != labels {
                    let removed = cache.labels.iter().any(|(id, old)| {
                        old.is_some() && labels.get(id).is_none_or(Option::is_none)
                    });
                    cache.labels = labels;
                    if removed {
                        // A selection pins the old cells even after their labels disappear.
                        self.transcript_view.discard_retained_selection();
                        for reader in [
                            self.overlay.as_mut(),
                            self.threads.dots.exchange_opener.as_deref_mut(),
                        ] {
                            if let Some(Overlay::Transcript(reader)) = reader {
                                reader.dot_view().discard_retained_selection();
                            }
                        }
                    }
                    self.paint_dot_messages(tui, /*history_page*/ false);
                }
            }
            Event::LatestMessage(id, at) => {
                if self.threads.dots.directory.discovery == Discovery::Loaded(id) {
                    self.threads.dots.directory.updated_at = Some(at);
                    self.repaint_agents_overview();
                }
            }
            Event::Discover => {
                if self.overview_selected_index().is_some()
                    && matches!(
                        self.threads.dots.directory.discovery,
                        Discovery::Idle | Discovery::Failed
                    )
                {
                    self.discover_dot_for_agents(server);
                }
            }
            Event::Discovered(id, catalog) => {
                Box::pin(self.install_dot_directory(tui, server, id, catalog)).await?;
            }
            Event::RestoreCodingView(id) => {
                if self.current_displayed_thread_id() == Some(id)
                    && let Some(bookmark) = self.threads.dots.saved_views.remove(&id)
                {
                    self.transcript_view.restore_bookmark(bookmark);
                }
            }
            Event::Open(target, origin) => self.request_dot(server, target, origin),
            Event::OptOut(id) => {
                if let Some(room) = &self.threads.dots.room
                    && id == room.generation
                    && self.thread_views.current().chat_widget.dot_room.as_ref()
                        == Some(&room.profile.messaging_room_id)
                {
                    if !self.config.features.enabled(Feature::TuiDots) {
                        self.leave_dot(tui, server, /*close*/ true).await?;
                    } else if room.viewer.is_empty()
                        && let HistoryState::NeedsSnapshot(origin) = room.history
                    {
                        // Only an interrupted PresentHistory needs to reopen in place.
                        let target = room.profile.id.clone();
                        self.request_dot(server, Some(target), origin);
                    }
                }
            }
            Event::Loaded(id, result) => {
                let Some(opening) = self
                    .chat_widget
                    .opening_dot
                    .take_if(|job| job.generation == id)
                else {
                    return Ok(());
                };
                let source = opening.source;
                if !self.config.features.enabled(Feature::TuiDots)
                    || self.current_displayed_thread_id() != source
                    || self.chat_widget.dot_room != opening.displayed
                {
                    return Ok(());
                }
                // Credentials may change between the worker's check and this queued event.
                let result = match result {
                    Ok(Some(mut room)) => self
                        .threads
                        .dots
                        .check_queued_login(&mut room.client)
                        .await
                        .map(|()| Some(room)),
                    other => other,
                };
                let parent = match opening.origin {
                    OpenOrigin::SideConversation(parent) => Some(parent),
                    OpenOrigin::CommandCenter(_) | OpenOrigin::Conversation => None,
                };
                if !matches!(&result, Ok(Some(_))) {
                    if self.dot_needs_initial_history() {
                        self.leave_dot(tui, server, /*close*/ true).await?;
                    } else if let Some(parent) = parent {
                        self.select_agent_thread(tui, server, parent).await?;
                    }
                }
                match result {
                    Ok(Some(loaded)) => {
                        let LoadedRoom {
                            client,
                            profile,
                            initial,
                        } = *loaded;
                        let main = parent
                            .or_else(|| source.and_then(|current| self.dot_parent(current)))
                            .or(source)
                            .or(self.threads.dots.origin);
                        let key = profile.messaging_room_id.clone();
                        let from_focused_dock = self.dot_open_owns_dock(opening.origin);
                        if opening.target.is_none() {
                            self.threads.dots.primary_id = Some(profile.id.clone());
                        }
                        let same_room = self.chat_widget.dot_room.as_ref() == Some(&key);
                        if same_room && initial.is_none() {
                            if from_focused_dock {
                                self.focus_workspace_composer(tui);
                            }
                            return Ok(());
                        }
                        // A retried first presentation has installed the widget but
                        // hasn't shown this room's history yet.
                        let close_dock = from_focused_dock
                            && self.local_settings.tui.close_command_center_on_chat_switch
                            && (!same_room || self.dot_needs_initial_history());
                        self.park_dot();
                        if let Some(previous) = self.threads.dots.room.take() {
                            self.threads
                                .dots
                                .parked
                                .insert(previous.profile.id.clone(), previous);
                        }
                        self.threads.dots.room =
                            self.threads.dots.parked.remove(&profile.id).filter(|room| {
                                room.profile.messaging_room_id == key
                                    && client.same_login(&room.client)
                            });
                        if initial.is_none() && self.threads.dots.room.is_none() {
                            return Ok(());
                        }
                        self.save_active_thread_state().await;
                        self.thread_views.detach();
                        if let Some(source) = source {
                            let bookmark = self.transcript_bookmark();
                            self.threads.dots.saved_views.insert(source, bookmark);
                        }
                        if let Some(main) = main {
                            self.threads.dots.memberships.insert(main, key.clone());
                        }
                        self.threads.dots.origin = main;
                        let init = self.chatwidget_init_for_forked_or_resumed_thread(
                            tui,
                            self.config.clone(),
                            /*initial_user_message*/ None,
                        );
                        self.replace_chat_widget(ChatWidget::new_for_dot(
                            init,
                            key,
                            &profile.display_name,
                        ));
                        if from_focused_dock && !close_dock {
                            self.focus_workspace_composer(tui);
                        }
                        self.sync_side_thread_ui();
                        let history = HistoryState::AwaitingPresentation(if close_dock {
                            opening.origin
                        } else {
                            OpenOrigin::Conversation
                        });
                        let room = match &mut self.threads.dots.room {
                            Some(room) => {
                                room.history = history;
                                if initial.is_some() {
                                    room.generation = id;
                                    room.paging = None;
                                    room.sync.restart();
                                    room.links.cancel_refresh();
                                    room.client = client;
                                }
                                room.profile = profile;
                                room
                            }
                            slot @ None => slot.insert(Room {
                                history,
                                previews: Default::default(),
                                reactions: HashMap::new(),
                                profile,
                                client,
                                input: None,
                                retry_draft: None,
                                reply_histories: Vec::new(),
                                reply_target: None,
                                reply_draft_source: None,
                                bookmark: None,
                                generation: id,
                                links: Default::default(),
                                messages: Vec::new(),
                                pending_sends: Vec::new(),
                                sends: sending::SendQueue::default(),
                                viewer: String::new(),
                                before: None,
                                paging: None,
                                member: String::new(),
                                sync: Default::default(),
                                retries: VecDeque::new(),
                            }),
                        };
                        let generation = room.generation;
                        // Queue initial history before forwarding live updates.
                        self.pending_thread_switch_resets += 1;
                        if let Some((snapshot, subscription)) = initial {
                            self.app_event_tx.send(AppEvent::Dot(Event::PresentHistory(
                                generation,
                                Some(snapshot),
                            )));
                            room.sync.poll = Some(AbortOnDropHandle::new(tokio::spawn(
                                subscription.forward(generation, self.app_event_tx.clone()),
                            )));
                        } else {
                            self.app_event_tx
                                .send(AppEvent::Dot(Event::PresentHistory(generation, None)));
                        }
                    }
                    Ok(None) => {
                        if self.chat_widget.dot_room.is_none() {
                            self.threads.dots.memberships.clear();
                        }
                        self.chat_widget.add_info_message(
                            "No primary Dot is set. Use the agent command center to open another Dot.".into(),
                            /*hint*/ None,
                        );
                    }
                    Err(err) if err.is::<LoginChanged>() => {
                        if let Some(room) = &self.threads.dots.room {
                            self.forget_dot_login(tui, server, room.generation).await?;
                        }
                        self.chat_widget.add_error_message(err.to_string());
                    }
                    Err(err) => self
                        .chat_widget
                        .add_error_message(format!("Could not open your Dot: {err}")),
                }
            }
            Event::PresentHistory(id, snapshot) => {
                self.pending_thread_switch_resets -= 1;
                let Some(room) = self.threads.dots.room_for_generation(id) else {
                    return Ok(());
                };
                if self.thread_views.current().chat_widget.dot_room.as_ref()
                    != Some(&room.profile.messaging_room_id)
                {
                    return Ok(());
                }
                // History and the parked composer are restored on a second event.
                if let Err(error) = room.client.check_login().await {
                    if error.is::<LoginChanged>() {
                        self.forget_dot_login(tui, server, id).await?;
                    } else {
                        self.leave_dot(tui, server, /*close*/ true).await?;
                        self.chat_widget.add_error_message(
                            "Could not verify your Dot login. Reopen /dot to try again.".into(),
                        );
                    }
                    return Ok(());
                }
                let header =
                    crate::dot::cell::Header::new(&room.profile.display_name, room.sync.activity);
                let bookmark = room.bookmark.take();
                let input = room.input.take();
                let reply_target = room.reply_target.take();
                let retry_draft = room.retry_draft.take();
                let history = std::mem::replace(&mut room.history, HistoryState::Presented);
                // A fresh snapshot can omit rows removed while disconnected.
                if snapshot.is_some() {
                    room.messages.clear();
                } else {
                    // Show the cached transcript immediately while checking for missed pushes.
                    room.sync.request_snapshot();
                }
                self.reset_for_thread_switch(tui)?;
                if let HistoryState::AwaitingPresentation(origin) = history
                    && self.dot_open_owns_dock(origin)
                {
                    self.close_command_center(tui, server).await;
                }
                self.insert_history_cell(tui, Box::new(header));
                if let Some(bookmark) = bookmark {
                    self.transcript_view.restore_bookmark(bookmark);
                }
                self.chat_widget.restore_thread_input_state(
                    input,
                    ThreadInputStateRestoreMode {
                        preserve_in_flight_turn: false,
                    },
                );
                self.chat_widget.dot_reply = reply_target;
                self.chat_widget.dot_retry_draft = retry_draft.map(|mut draft| {
                    draft.composer_revision = draft
                        .composer_revision
                        .map(|_| self.chat_widget.composer_text_revision());
                    draft
                });
                if let Some(snapshot) = snapshot {
                    self.update_dot_history(tui, id, snapshot);
                } else {
                    let has_older = self
                        .threads
                        .dots
                        .room
                        .as_ref()
                        .is_some_and(|room| room.before.is_some());
                    self.scrollback_has_older_history = has_older;
                    if has_older {
                        self.transcript_view.history =
                            crate::pager_overlay::TranscriptHistoryState::Partial;
                    }
                    self.reconcile_dot_retry_draft();
                    self.paint_dot_messages(tui, /*history_page*/ false);
                }
                if let Some(room) = self.threads.dots.room.as_mut() {
                    room.observe_tail();
                }
                self.sync_dot_footer();
                self.restore_next_dot_send();
            }
            Event::Older(id, Err(error))
            | Event::PageUpdated(id, Err(error))
            | Event::Refreshed(id, Err(error))
                if error.is::<LoginChanged>() || error.is::<RoomUnavailable>() =>
            {
                if error.is::<LoginChanged>() {
                    self.forget_dot_login(tui, server, id).await?;
                } else if let Some(room) = self.threads.dots.room_for_generation(id) {
                    let dot = room.profile.id.clone();
                    self.revoke_dot_access(tui, server, &dot).await?;
                }
            }
            Event::Older(id, result) => {
                use crate::pager_overlay::TranscriptHistoryState;
                if let Some(room) = self.threads.dots.room_for_generation(id) {
                    room.paging = None;
                    if std::mem::take(&mut room.sync.refresh_older_page) && result.is_ok() {
                        room.start_older_read(&self.app_event_tx);
                        return Ok(());
                    }
                    let thread_view = self.thread_views.current();
                    if thread_view.chat_widget.dot_room.as_ref()
                        != Some(&room.profile.messaging_room_id)
                    {
                        if let Ok(page) = result {
                            room.before = page
                                .older()
                                .filter(|cursor| Some(cursor) != room.before.as_ref());
                            room.append_new_messages(page.items);
                        }
                        room.sync.refresh_after_paging();
                        room.start_read(&self.app_event_tx);
                        return Ok(());
                    }
                    let history = match &self.overlay {
                        Some(Overlay::Transcript(overlay)) if !overlay.is_dot_exchange() => {
                            overlay.history_state()
                        }
                        _ => thread_view.transcript_view.history,
                    };
                    let jumping = history == TranscriptHistoryState::LoadingBeginning;
                    let state = match result {
                        Ok(page) => {
                            let cursor = page.older().filter(|c| room.before.as_ref() != Some(c));
                            self.thread_views.current_mut().scrollback_has_older_history =
                                cursor.is_some();
                            room.before = cursor;
                            room.append_new_messages(page.items);
                            self.reconcile_dot_retry_draft();
                            self.paint_dot_messages(tui, /*history_page*/ true);
                            match (self.scrollback_has_older_history, jumping) {
                                (false, _) => TranscriptHistoryState::Complete,
                                (true, true) => TranscriptHistoryState::LoadingBeginning,
                                (true, false) => TranscriptHistoryState::Partial,
                            }
                        }
                        Err(_) => TranscriptHistoryState::Failed,
                    };
                    self.transcript_view.history = state;
                    if let Some(Overlay::Transcript(overlay)) = self.overlay.as_mut()
                        && !overlay.is_dot_exchange()
                    {
                        overlay.set_history_state(state);
                    } else if jumping && state == TranscriptHistoryState::Complete {
                        let view = self.thread_views.current_mut();
                        view.transcript_view
                            .finish_jump_to_beginning(&view.transcript_cells);
                    }
                }
            }
            Event::Live(id, batch) => {
                self.dot_live_batch(tui, id, batch);
            }
            Event::TypingExpired(id, until) => {
                if let Some(room) = self.threads.dots.room_for_generation(id)
                    && room.sync.typing.expire(until)
                    && self.thread_views.current().chat_widget.dot_room.as_ref()
                        == Some(&room.profile.messaging_room_id)
                {
                    self.chat_widget.set_dot_typing(/*label*/ None);
                }
            }
            Event::Retry(id) => {
                if let Some(room) = self.threads.dots.room_for_generation(id) {
                    let counts_known = room.sync.reply_counts_known();
                    room.sync.retry();
                    for history in &mut room.reply_histories {
                        history.retry();
                    }
                    if counts_known != room.sync.reply_counts_known()
                        && self.thread_views.current().chat_widget.dot_room.as_ref()
                            == Some(&room.profile.messaging_room_id)
                    {
                        self.paint_dot_messages(tui, /*history_page*/ false);
                    }
                }
            }
            Event::PageUpdated(id, result) => {
                self.dot_page_updated(tui, id, result);
            }
            Event::Refreshed(id, result) => self.finish_dot_snapshot(tui, id, result),
            Event::ReadFinished(id, at, ok) => {
                if let Some(room) = self.threads.dots.room_for_generation(id) {
                    room.sync.read_task = None;
                    if ok {
                        room.sync.viewer_read = room.sync.viewer_read.max(Some(at));
                    }
                }
            }
            Event::Replies(id, result) => {
                let room = self
                    .threads
                    .dots
                    .rooms_mut()
                    .find(|room| room.reply_histories.iter().any(|e| e.generation == id));
                if let Some(room) = room {
                    if result
                        .as_ref()
                        .is_err_and(anyhow::Error::is::<LoginChanged>)
                    {
                        let generation = room.generation;
                        self.forget_dot_login(tui, server, generation).await?;
                    } else {
                        if result
                            .as_ref()
                            .is_err_and(anyhow::Error::is::<RoomUnavailable>)
                        {
                            // The filtered endpoint can be disabled while the room is still accessible.
                            room.sync.retry();
                            room.sync.request_snapshot();
                        }
                        if let Some(index) =
                            room.reply_histories.iter().position(|e| e.generation == id)
                        {
                            let messages = room.reply_histories[index].receive(result);
                            room.reply_draft_source
                                .take_if(|s| room.reply_histories[index].verifying(&s.message.id));
                            let repaint = !messages.is_empty()
                                && self.thread_views.current().chat_widget.dot_room.as_ref()
                                    == Some(&room.profile.messaging_room_id);
                            room.store_messages(messages, history::Window::Replies(index));
                            if repaint {
                                self.paint_dot_messages(tui, /*history_page*/ false);
                            }
                        }
                    }
                }
            }
            Event::React(generation, message, emoji) => {
                self.start_dot_reaction(tui, server, generation, message, emoji)
            }
            Event::ReactionFinished(message, attempt, delivery) => {
                self.finish_dot_reaction(tui, message, attempt, delivery)
            }
            Event::Send {
                room,
                draft,
                reply_to,
                retry,
            } => self.send_dot_message(tui, server, room, *draft, reply_to, retry),
            Event::FilePreview(job, id, preview) => self.finish_dot_preview(tui, job, id, preview),
            Event::UploadPreview {
                generation,
                attempt,
                index,
                mut uploaded,
                pixels,
            } => {
                let Some(room) =
                    self.threads.dots.rooms_mut().find(|room| {
                        room.sends.generation == generation && !room.viewer.is_empty()
                    })
                else {
                    return Ok(());
                };
                if let Ok(id) = uploaded.try_recv() {
                    room.previews.insert(id, Some(pixels.clone()));
                }
                if let Some(pending) = room.pending_sends.iter_mut().find(|p| p.attempt == attempt)
                    && let Some(crate::dot::transport::Attachment::File { preview, .. }) =
                        Arc::make_mut(&mut pending.message)
                            .content
                            .attachments
                            .get_mut(index)
                {
                    *preview = Some(pixels);
                }
                if self.thread_views.current().chat_widget.dot_room.as_ref()
                    == Some(&room.profile.messaging_room_id)
                {
                    self.paint_dot_messages(tui, /*history_page*/ false);
                }
            }
            Event::ImageUploadProgress {
                generation,
                attempt,
                request,
                images,
                completed,
                saved,
            } => {
                let visible = if let Some(room) = self
                    .threads
                    .dots
                    .rooms_mut()
                    .find(|room| room.sends.generation == generation)
                    && let Some(pending) =
                        room.pending_sends.iter_mut().find(|p| p.attempt == attempt)
                {
                    pending.update_upload(request, images, completed, &mut room.previews);
                    let _ = saved.send(());
                    self.thread_views.current().chat_widget.dot_room.as_ref()
                        == Some(&room.profile.messaging_room_id)
                } else {
                    false
                };
                if visible {
                    self.paint_dot_messages(tui, /*history_page*/ false);
                }
            }
            Event::Sent {
                generation,
                request,
                result,
            } => self.finish_dot_send(tui, generation, request, result.map(|message| *message)),
        }
        if self.config.features.enabled(Feature::TuiDots) {
            for room in self.threads.dots.rooms_mut() {
                room.start_read(&self.app_event_tx);
            }
            self.update_exchange();
            self.resolve_dot_links(server);
        }
        tui.frame_requester().schedule_frame();
        Ok(())
    }

    pub(super) fn park_dot(&mut self) {
        if self.chat_widget.dot_room.is_none() {
            return;
        }
        if let Some(room) = self.threads.dots.room.as_mut() {
            room.previews.pause();
            room.links.automations = Default::default();
            room.sync.blur();
            // PresentHistory takes the parked state before editing resumes.
            // If opening was interrupted, the new widget doesn't own it yet.
            if room.input.is_some() || room.reply_target.is_some() || room.retry_draft.is_some() {
                return;
            }
            let thread_view = self.thread_views.current_mut();
            room.input = thread_view.chat_widget.capture_thread_input_state();
            room.reply_target = thread_view.chat_widget.dot_reply.take();
            room.retry_draft = thread_view
                .chat_widget
                .dot_retry_draft
                .take()
                .map(|mut draft| {
                    draft.composer_revision = draft.composer_revision.filter(|revision| {
                        *revision == thread_view.chat_widget.composer_text_revision()
                    });
                    draft
                });
            room.bookmark = Some(thread_view.transcript_bookmark());
        }
    }

    pub(super) async fn leave_dot(
        &mut self,
        tui: &mut tui::Tui,
        server: &mut AppServerSession,
        close: bool,
    ) -> Result<()> {
        self.close_dot_exchange(tui);
        if let Some(origin) = self.threads.dots.origin {
            self.select_agent_thread(tui, server, origin).await?;
            if self.active_thread_id() == Some(origin) {
                self.threads.dots.origin = None;
            }
        } else if !close {
            self.open_agents_overview(server);
        }
        if close {
            if self.chat_widget.dot_room.is_some() {
                self.park_dot();
                self.reset_for_thread_switch(tui)?;
                let init = self.chatwidget_init_for_forked_or_resumed_thread(
                    tui,
                    self.config.clone(),
                    /*initial_user_message*/ None,
                );
                self.replace_chat_widget(ChatWidget::new_with_app_event(init));
                self.open_agents_overview(server);
            }
            self.threads.dots.origin = None;
            if let Some(room) = &self.threads.dots.room {
                let id = room.profile.id.clone();
                self.threads.dots.close_room(&id);
            }
            self.sync_side_thread_ui();
        }
        Ok(())
    }

    fn dot_parent(&self, current: ThreadId) -> Option<ThreadId> {
        self.docked_agent()
            .filter(|(_, agent)| *agent == current)
            .map(|(owner, _)| owner)
            .or_else(|| self.active_side_parent_thread_id())
    }

    pub(super) async fn cycle_dot(
        &mut self,
        tui: &mut tui::Tui,
        server: &mut AppServerSession,
    ) -> Result<bool> {
        if self.chat_widget.dot_room.is_some() {
            self.leave_dot(tui, server, /*close*/ false).await?;
            return Ok(true);
        }
        if !self.config.features.enabled(Feature::TuiDots) {
            return Ok(false);
        }
        if let Some(current) = self.current_displayed_thread_id() {
            let target = self.side_conversation_target(current);
            let parent = self.dot_parent(current);
            if let Some(key) = self
                .threads
                .dots
                .memberships
                .get(&parent.unwrap_or(current))
                && (target.is_none() || target == parent)
            {
                let dot = self
                    .threads
                    .dots
                    .room
                    .iter()
                    .chain(self.threads.dots.parked.values())
                    .find(|room| &room.profile.messaging_room_id == key)
                    .map(|room| room.profile.id.clone());
                let origin = parent.map_or(OpenOrigin::Conversation, OpenOrigin::SideConversation);
                self.request_dot(server, dot, origin);
                tui.frame_requester().schedule_frame();
                return Ok(true);
            }
        }
        Ok(false)
    }
}

#[cfg(test)]
#[path = "reply_tests.rs"]
mod reply_tests;
#[cfg(test)]
#[path = "reader_tests.rs"]
mod tests;
#[cfg(test)]
pub(crate) use tests::connect_with_stable_fixture_login;
