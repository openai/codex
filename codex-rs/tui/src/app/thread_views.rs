//! The selected conversation's identity and local presentation. The selection identifies
//! the visible transcript even while its event channel is detached.

use super::App;
use super::InitialHistoryReplayBuffer;
use super::native_history::NativeHistory;
use super::recap::RecapState;
use super::startup_prompts::SkillLoadWarningState;
use super::thread_events::ThreadEventStore;
use crate::app_backtrack::BacktrackState;
use crate::backend_id::BackendId;
use crate::backend_id::ThreadKey;
use crate::chatwidget::ChatWidget;
use crate::history_cell::HistoryCell;
use crate::terminal_hyperlinks::HyperlinkLine;
use crate::transcript_reflow::TranscriptReflowState;
use crate::transcript_view::TranscriptBookmark;
use crate::transcript_view::TranscriptView;
use codex_protocol::ThreadId;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::ops::Deref;
use std::ops::DerefMut;
use std::sync::Arc;
use std::sync::Weak;
use tokio::sync::Mutex;

pub(super) enum ParkedView {
    Root(Box<super::root_view::RootContext>),
    Agent,
}

/// A widget and the history it has committed share one lifetime.
pub(crate) struct ThreadView {
    /// None while detached. An attached view can keep receiving events after
    /// a gap, but only a matching store permits reusing it after a switch.
    source: Option<Weak<Mutex<ThreadEventStore>>>,
    /// The task this editor was opened from. A directly resumed agent can be
    /// its own root even when the server reports a parent. Detaching a stream
    /// preserves this relationship.
    pub(super) task_root: Option<ThreadKey>,
    /// Events arriving before this editor has a confirmed root session.
    pub(super) startup_events: VecDeque<super::ThreadBufferedEvent>,
    /// Accepted editor actions awaiting focus, replayed in arrival order.
    /// Redundant refreshes coalesce; accepted actions and their replies do not.
    pub(super) focus_updates: VecDeque<super::AppEvent>,
    pub(super) parked: Option<ParkedView>,
    pub(crate) chat_widget: ChatWidget,
    pub(super) provider_fallback: Option<crate::app_server_session::ProviderModelFallback>,
    pub(crate) transcript_cells: Vec<Arc<dyn HistoryCell>>,
    pub(crate) transcript_view: TranscriptView,
    /// Reading revision to rebind when the new snapshot has finished replaying.
    pub(super) before_replay: Option<TranscriptView>,
    pub(super) native_history: NativeHistory,
    pub(crate) deferred_history_lines: Vec<HyperlinkLine>,
    pub(super) has_emitted_history_lines: bool,
    pub(super) transcript_reflow: TranscriptReflowState,
    pub(super) initial_history_replay_buffer: Option<InitialHistoryReplayBuffer>,
    pub(crate) scrollback_has_older_history: bool,
    /// The foreground loop owns stream pacing; stopped animations have no timer.
    pub(crate) commit_animation: Option<tokio::time::Interval>,
    pub(super) skill_load_warnings: SkillLoadWarningState,
    pub(crate) backtrack: BacktrackState,
    /// Rebuild terminal scrollback from retained cells on the next draw after backtracking.
    pub(crate) backtrack_render_pending: bool,
    pub(super) recap: RecapState,
}

impl ThreadView {
    pub(super) fn root_thread_id(&self) -> Option<ThreadId> {
        self.task_root.map(|key| key.thread_id)
    }

    pub(super) fn detach(&mut self) {
        self.source = None;
    }

    /// A missing completion can leave a passive editor holding its sleep inhibitor.
    pub(super) fn retire_subscription(&mut self) {
        self.detach();
        if self.chat_widget.is_agent_turn_running() {
            self.chat_widget.finish_closed_turn();
        }
    }

    pub(super) fn take_reading_for_replay(&mut self) -> TranscriptView {
        self.before_replay
            .take()
            .unwrap_or_else(|| self.transcript_view.take_for_replay(&self.transcript_cells))
    }

    /// These interactions are completed by foreground handlers. Approvals
    /// still pending on return can be recovered from the request ledger.
    pub(super) fn can_park(&self) -> bool {
        self.chat_widget.external_editor_state() == super::ExternalEditorState::Closed
            && !self.chat_widget.has_active_modal()
            && !self.chat_widget.has_pending_protected_request()
            && !self.chat_widget.fork_in_progress
            && !self.recap.has_in_flight_request()
    }

    pub(super) fn matches_backend_config(&self, config: &super::Config) -> bool {
        let retained = self.chat_widget.config_ref();
        retained.features == config.features && retained.model_providers == config.model_providers
    }

    pub(super) fn matches_account(&self, account: &ChatWidget) -> bool {
        let widget = &self.chat_widget;
        widget.quota_provider_id() == account.quota_provider_id()
            && widget.status_account_display() == account.status_account_display()
            && widget.account_plan == account.account_plan
            && widget.has_chatgpt_account() == account.has_chatgpt_account()
    }

    pub(super) fn event_store(&self) -> Option<Arc<Mutex<ThreadEventStore>>> {
        self.source.as_ref()?.upgrade()
    }

    pub(super) fn receives_from(&self, store: &Arc<Mutex<ThreadEventStore>>) -> bool {
        self.source
            .as_ref()
            .is_some_and(|source| source.ptr_eq(&Arc::downgrade(store)))
    }

    pub(super) fn new(chat_widget: ChatWidget) -> Self {
        Self {
            source: None,
            task_root: None,
            startup_events: VecDeque::new(),
            focus_updates: VecDeque::new(),
            parked: None,
            chat_widget,
            provider_fallback: None,
            transcript_cells: Vec::new(),
            transcript_view: TranscriptView::default(),
            before_replay: None,
            native_history: NativeHistory::default(),
            deferred_history_lines: Vec::new(),
            has_emitted_history_lines: false,
            transcript_reflow: TranscriptReflowState::default(),
            initial_history_replay_buffer: None,
            scrollback_has_older_history: false,
            commit_animation: None,
            skill_load_warnings: SkillLoadWarningState::default(),
            backtrack: BacktrackState::default(),
            backtrack_render_pending: false,
            recap: RecapState::default(),
        }
    }

    pub(super) fn open_warnings(&mut self) {
        self.chat_widget.open_warnings(&self.transcript_cells);
    }

    pub(super) fn sync_warnings(&mut self) {
        self.chat_widget.sync_warnings(&self.transcript_cells);
    }

    pub(super) fn retain_native_history(&mut self) {
        self.native_history.retain(&self.transcript_cells);
    }

    pub(super) fn transcript_needs_history(&mut self) -> bool {
        self.transcript_view.needs_history(&self.transcript_cells)
    }

    pub(crate) fn scroll_transcript(&mut self, rows: isize) {
        self.transcript_view.scroll(&self.transcript_cells, rows);
    }

    pub(crate) fn jump_to_transcript_entry(&mut self, index: usize) {
        self.transcript_view
            .jump_to_entry(&self.transcript_cells, index);
    }

    pub(crate) fn transcript_bookmark(&mut self) -> TranscriptBookmark {
        self.transcript_view.bookmark(&self.transcript_cells)
    }

    pub(super) fn begin_transcript_selection(&mut self) -> bool {
        self.transcript_view
            .begin_select_mode(&self.transcript_cells)
    }

    pub(super) fn end_transcript_selection(&mut self) {
        self.transcript_view.end_selection(&self.transcript_cells);
    }

    pub(super) fn tick_transcript_selection(&mut self) -> bool {
        self.transcript_view.tick_selection(&self.transcript_cells)
    }
}

/// The startup editor has a backend before it receives a thread ID.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum ViewAddress {
    Pending(BackendId),
    Thread(ThreadKey),
}

impl ViewAddress {
    fn key(self) -> Option<ThreadKey> {
        match self {
            Self::Pending(_) => None,
            Self::Thread(key) => Some(key),
        }
    }
}

pub(crate) struct ThreadViews {
    selected: ViewAddress,
    views: HashMap<ViewAddress, Box<ThreadView>>,
    /// The link opener holds the target alive for the duration of navigation.
    pub(super) linked_child: Weak<ThreadKey>,
}

impl ThreadViews {
    pub(super) fn new(backend_id: BackendId, chat_widget: ChatWidget) -> Self {
        let selected = ViewAddress::Pending(backend_id);
        Self {
            selected,
            views: HashMap::from([(selected, Box::new(ThreadView::new(chat_widget)))]),
            linked_child: Weak::new(),
        }
    }

    pub(super) fn current_key(&self) -> Option<ThreadKey> {
        self.selected.key()
    }

    pub(super) fn selected_backend_id(&self) -> BackendId {
        match self.selected {
            ViewAddress::Pending(backend_id) => backend_id,
            ViewAddress::Thread(key) => key.backend_id,
        }
    }

    pub(super) fn bind_pending(&mut self, backend_id: BackendId) {
        self.current_mut().task_root = None;
        self.current_mut().startup_events.clear();
        self.bind_current(ViewAddress::Pending(backend_id), /*source*/ None);
    }

    /// Stop routing events to the view while continuing to display its transcript.
    pub(super) fn detach(&mut self) {
        self.current_mut().detach();
    }

    pub(crate) fn current(&self) -> &ThreadView {
        &self.views[&self.selected]
    }

    pub(crate) fn current_mut(&mut self) -> &mut ThreadView {
        let Some(view) = self.views.get_mut(&self.selected) else {
            unreachable!("the selected key always has a view");
        };
        view
    }

    pub(super) fn get(&self, key: ThreadKey) -> Option<&ThreadView> {
        self.views.get(&ViewAddress::Thread(key)).map(Box::as_ref)
    }

    pub(super) fn get_mut(&mut self, key: ThreadKey) -> Option<&mut ThreadView> {
        self.views
            .get_mut(&ViewAddress::Thread(key))
            .map(Box::as_mut)
    }

    pub(super) fn retire_passive_subscription(&mut self, key: ThreadKey) {
        if self.current_key() != Some(key)
            && let Some(view) = self.get_mut(key)
        {
            view.retire_subscription();
        }
    }

    pub(super) fn iter_mut(
        &mut self,
    ) -> impl Iterator<Item = (Option<ThreadKey>, &mut ThreadView)> {
        self.views
            .iter_mut()
            .map(|(address, view)| (address.key(), view.as_mut()))
    }

    pub(super) fn insert(&mut self, key: ThreadKey, mut view: ThreadView) {
        if self.current_key() != Some(key) {
            view.chat_widget.park_view(key);
        }
        self.views.insert(ViewAddress::Thread(key), Box::new(view));
    }

    /// Select another resident view and borrow both widgets to hand off terminal state.
    pub(super) fn switch(&mut self, key: ThreadKey) -> Option<(&mut ThreadView, &mut ThreadView)> {
        let destination = ViewAddress::Thread(key);
        if destination == self.selected {
            return None;
        }
        let [Some(previous), Some(next)] =
            self.views.get_disjoint_mut([&self.selected, &destination])
        else {
            return None;
        };
        if let Some(key) = self.selected.key() {
            previous.transcript_view.document_links = false;
            previous.chat_widget.leave_focus(key);
        }
        next.chat_widget.view_id().set_parked_key(/*key*/ None);
        self.selected = destination;
        Some((previous, next))
    }

    pub(super) fn remove(&mut self, key: ThreadKey) -> Option<Box<ThreadView>> {
        if self.current_key() == Some(key) {
            return None;
        }
        self.views.remove(&ViewAddress::Thread(key))
    }

    pub(super) fn owns_parked_view(
        &self,
        key: ThreadKey,
        store: &Arc<Mutex<ThreadEventStore>>,
    ) -> bool {
        self.get(key)
            .is_some_and(|view| view.parked.is_some() && view.receives_from(store))
    }

    fn bind_current(
        &mut self,
        address: ViewAddress,
        source: Option<Weak<Mutex<ThreadEventStore>>>,
    ) {
        self.current_mut().source = source;
        if address != self.selected {
            let Some(view) = self.views.remove(&self.selected) else {
                unreachable!("the selected key always has a view");
            };
            self.views.insert(address, view);
            self.selected = address;
        }
    }
}

impl App {
    pub(super) fn view_for_thread(&self, id: ThreadId) -> Option<&ThreadView> {
        self.thread_views
            .get_including_voice(self.thread_view_key(id), &self.background_voice)
    }

    pub(super) fn view_for_thread_mut(&mut self, id: ThreadId) -> Option<&mut ThreadView> {
        let key = self.thread_view_key(id);
        self.thread_views
            .get_including_voice_mut(key, &mut self.background_voice)
    }

    /// A detached peer can still be visible beside the selected conversation.
    pub(super) fn invalidate_thread_view(&mut self, key: ThreadKey) {
        if self.thread_views.current_key() == Some(key) {
            if let Some(source) = &mut self.thread_views.current_mut().source {
                *source = Weak::new();
            }
        } else if self.side_pair_key(key.thread_id).is_some() {
            if let Some(view) = self.thread_views.get_mut(key) {
                view.detach();
            }
        } else {
            self.thread_views.remove(key);
        }
    }

    pub(super) fn retains_current_side(&self) -> bool {
        self.thread_views.current_key().is_some_and(|key| {
            self.threads
                .retains_side_view(key, self.thread_views.current())
        })
    }

    pub(super) fn retain_views_for_reset(&mut self, keep_subscribed_views: bool) {
        let peers: std::collections::HashSet<_> = self
            .threads
            .side_threads
            .iter()
            .map(|(child, side)| (side.parent_thread_id, *child))
            .chain(self.docked_agent())
            .flat_map(|(parent, child)| [self.thread_view_key(parent), self.thread_view_key(child)])
            .collect();
        let selected = self.thread_views.selected;
        self.thread_views.views.retain(|key, view| {
            if *key == selected
                || (keep_subscribed_views && view.chat_widget.cloud_connection_pending())
            {
                return true;
            }
            if keep_subscribed_views
                && view.parked.is_some()
                && key
                    .key()
                    .and_then(|key| self.threads.parked_stores.get(&key))
                    .is_some_and(|parked| view.receives_from(&parked.store))
            {
                return true;
            }
            view.parked = None;
            if key
                .key()
                .is_some_and(|key| self.threads.retains_side_view(key, view))
            {
                return true;
            }
            view.retire_subscription();
            key.key().is_some_and(|key| peers.contains(&key))
        });
    }

    /// Keep the receiver, but require a fresh snapshot before returning to a
    /// view whose subscription skipped events.
    pub(super) fn note_thread_stream_gap(&mut self, key: ThreadKey) {
        if let Some(channel) = self.threads.thread_event_channels.get_mut(&key.thread_id)
            && channel
                .backend_id
                .is_none_or(|owner| owner == key.backend_id)
        {
            channel.mark_history_gap();
        }
        if self
            .thread_views
            .get(key)
            .is_some_and(|view| view.parked.is_some())
        {
            self.invalidate_parked_view(key);
        } else {
            self.invalidate_thread_view(key);
        }
    }

    pub(super) fn note_backend_stream_gap(&mut self, owner: BackendId) {
        let channels = self
            .threads
            .thread_event_channels
            .keys()
            .map(|id| self.thread_view_key(*id));
        let views = self
            .thread_views
            .views
            .keys()
            .filter_map(|address| address.key());
        let keys: std::collections::HashSet<_> = channels
            .chain(views)
            .filter(|key| key.backend_id == owner)
            .collect();
        for key in keys {
            self.note_thread_stream_gap(key);
            self.thread_views.retire_passive_subscription(key);
        }
    }

    pub(super) fn selected_backend_id(&self) -> BackendId {
        self.thread_views.selected_backend_id()
    }

    #[cfg(test)]
    pub(super) fn bind_test_backend(&mut self, backend_id: BackendId) {
        let address = match self.thread_views.selected {
            ViewAddress::Pending(_) => ViewAddress::Pending(backend_id),
            ViewAddress::Thread(key) => ViewAddress::Thread(backend_id.thread(key.thread_id)),
        };
        if let Some(root) = self.task_root
            && root.backend_id != backend_id
        {
            let key = backend_id.thread(root.thread_id);
            if let Some(agents) = self.threads.agents.roots.remove(&root) {
                self.threads.agents.roots.insert(key, agents);
            }
            self.task_root = Some(key);
        }
        let source = self.thread_views.current().source.clone();
        self.thread_views.bind_current(address, source);
    }

    /// A confirmed task starts a navigation tree even when the stream
    /// has not yet attached or the server reports a different ancestor.
    pub(super) fn bind_task_root(&mut self, thread_id: ThreadId) -> ThreadKey {
        let key = self.thread_view_key(thread_id);
        if self.task_root != Some(key) {
            let pending = std::mem::take(&mut self.threads.agents.pending);
            if self.threads.parked_stores.contains_key(&key)
                && let Some(agents) = self.threads.agents.roots.get_mut(&key)
            {
                agents.begin_visit(thread_id, pending.is_parent_owned(thread_id));
            } else {
                self.threads.agents.roots.insert(key, pending);
            }
            self.recap.reset_for_new_thread(std::time::Instant::now());
            self.task_root = Some(key);
        }
        key
    }

    pub(super) fn active_thread_id(&self) -> Option<ThreadId> {
        self.thread_views.current().source.as_ref()?;
        self.current_displayed_thread_id()
    }

    pub(super) fn current_displayed_thread_id(&self) -> Option<ThreadId> {
        self.thread_views.current_key().map(|key| key.thread_id)
    }

    /// Foreground notifications also affect parked editors on the same server.
    pub(super) fn displayed_backend_editors(
        &mut self,
        owner: BackendId,
    ) -> impl Iterator<Item = (Option<ThreadKey>, &mut ChatWidget)> {
        let selected = self.thread_views.current_key();
        self.thread_views
            .iter_including_voice_mut(&mut self.background_voice)
            .filter(move |(key, _)| {
                *key == selected || key.is_some_and(|key| key.backend_id == owner)
            })
            .map(|(key, view)| (key, &mut view.chat_widget))
    }

    pub(super) fn refresh_parked_plugin_inventory(&mut self, owner: BackendId) {
        self.invalidate_cloud_account_skills(owner);
        let selected = self.thread_views.current_key();
        for (key, widget) in self.displayed_backend_editors(owner) {
            if key != selected {
                widget.invalidate_plugin_inventory();
                widget.refresh_connector_mentions(/*force_refresh*/ true);
                widget.refresh_plugin_mentions();
            }
        }
    }

    pub(super) fn thread_view_key(&self, thread_id: ThreadId) -> ThreadKey {
        self.thread_backend_id(thread_id)
            .unwrap_or_else(|| self.selected_backend_id())
            .thread(thread_id)
    }

    fn thread_event_source(&self, key: ThreadKey) -> Weak<Mutex<ThreadEventStore>> {
        self.threads
            .thread_event_channels
            .get(&key.thread_id)
            .filter(|channel| {
                channel
                    .backend_id
                    .is_none_or(|owner| owner == key.backend_id)
            })
            .map(|channel| Arc::downgrade(&channel.store))
            .unwrap_or_default()
    }

    pub(super) fn insert_attached_widget(
        &mut self,
        key: ThreadKey,
        widget: ChatWidget,
        task_root: Option<ThreadKey>,
    ) {
        let mut view = ThreadView::new(widget);
        view.task_root = task_root;
        view.source = Some(self.thread_event_source(key));
        self.thread_views.insert(key, view);
    }

    /// Attach a thread or install a pending selection on the current backend.
    pub(super) fn bind_thread_view(&mut self, thread_id: Option<ThreadId>) {
        let address = match thread_id {
            Some(id) => ViewAddress::Thread(self.thread_view_key(id)),
            None => ViewAddress::Pending(self.selected_backend_id()),
        };
        let source = address.key().map(|key| self.thread_event_source(key));
        self.thread_views.bind_current(address, source);
    }
}

// Existing UI handlers act on the selected conversation. Handlers that also borrow app-wide
// state can split that borrow explicitly at `thread_views.current_mut()`.
impl Deref for App {
    type Target = ThreadView;

    fn deref(&self) -> &Self::Target {
        self.thread_views.current()
    }
}

impl DerefMut for App {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.thread_views.current_mut()
    }
}
