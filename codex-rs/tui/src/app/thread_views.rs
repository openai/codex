//! The selected conversation's identity and local presentation. The selection identifies
//! the visible transcript even while its event channel is detached.

use super::App;
use super::InitialHistoryReplayBuffer;
use super::native_history::NativeHistory;
use super::recap::RecapState;
use super::startup_prompts::SkillLoadWarningState;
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
use std::ops::Deref;
use std::ops::DerefMut;
use std::sync::Arc;
use std::sync::Weak;

/// A widget and the history it has committed share one lifetime.
pub(crate) struct ThreadView {
    pub(crate) chat_widget: ChatWidget,
    pub(crate) transcript_cells: Vec<Arc<dyn HistoryCell>>,
    pub(crate) transcript_view: TranscriptView,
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
    pub(super) fn new(chat_widget: ChatWidget) -> Self {
        Self {
            chat_widget,
            transcript_cells: Vec::new(),
            transcript_view: TranscriptView::default(),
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

#[derive(Clone, Copy)]
enum Selection {
    Pending(BackendId),
    Attached(ThreadKey),
    Detached(ThreadKey),
}

impl Selection {
    fn key(self) -> Option<ThreadKey> {
        match self {
            Selection::Pending(_) => None,
            Selection::Attached(key) | Selection::Detached(key) => Some(key),
        }
    }
}

pub(crate) struct ThreadViews {
    selected: Selection,
    // Startup has a single view until the server assigns its thread key.
    views: HashMap<Option<ThreadKey>, Box<ThreadView>>,
    /// The link opener holds the target alive for the duration of navigation.
    pub(super) linked_child: Weak<ThreadKey>,
}

impl ThreadViews {
    pub(super) fn new(backend_id: BackendId, chat_widget: ChatWidget) -> Self {
        Self {
            selected: Selection::Pending(backend_id),
            views: HashMap::from([(None, Box::new(ThreadView::new(chat_widget)))]),
            linked_child: Weak::new(),
        }
    }

    pub(super) fn current_key(&self) -> Option<ThreadKey> {
        self.selected.key()
    }

    pub(super) fn selected_backend_id(&self) -> BackendId {
        match self.selected {
            Selection::Pending(backend_id) => backend_id,
            Selection::Attached(key) | Selection::Detached(key) => key.backend_id,
        }
    }

    /// Stop routing events to the view while continuing to display its transcript.
    pub(super) fn detach(&mut self) {
        if let Selection::Attached(key) = self.selected {
            self.selected = Selection::Detached(key);
        }
    }

    pub(crate) fn current(&self) -> &ThreadView {
        &self.views[&self.current_key()]
    }

    pub(crate) fn current_mut(&mut self) -> &mut ThreadView {
        let key = self.current_key();
        let Some(view) = self.views.get_mut(&key) else {
            unreachable!("the selected key always has a view");
        };
        view
    }

    pub(super) fn get_mut(&mut self, key: ThreadKey) -> Option<&mut ThreadView> {
        self.views.get_mut(&Some(key)).map(Box::as_mut)
    }

    pub(super) fn insert(&mut self, key: ThreadKey, view: ThreadView) {
        if self.current_key() != Some(key) {
            view.chat_widget.view_id().set_parked_key(Some(key));
        }
        self.views.insert(Some(key), Box::new(view));
    }

    pub(super) fn remove(&mut self, key: ThreadKey) {
        if self.current_key() != Some(key) {
            self.views.remove(&Some(key));
        }
    }

    fn bind_current(&mut self, selection: Selection) {
        let previous = self.current_key();
        let key = selection.key();
        if previous != key {
            let Some(view) = self.views.remove(&previous) else {
                unreachable!("the selected key always has a view");
            };
            self.views.insert(key, view);
        }
        self.selected = selection;
    }
}

impl App {
    pub(super) fn active_thread_id(&self) -> Option<ThreadId> {
        match self.thread_views.selected {
            Selection::Attached(key) => Some(key.thread_id),
            Selection::Detached(_) | Selection::Pending(_) => None,
        }
    }

    pub(super) fn current_displayed_thread_id(&self) -> Option<ThreadId> {
        self.thread_views.current_key().map(|key| key.thread_id)
    }

    pub(super) fn thread_view_key(&self, thread_id: ThreadId) -> ThreadKey {
        self.conversation_backend_id(Some(thread_id))
            .unwrap_or_else(|| self.thread_views.selected_backend_id())
            .thread(thread_id)
    }

    /// Attach a thread or install a pending selection on the current backend.
    pub(super) fn bind_thread_view(&mut self, thread_id: Option<ThreadId>) {
        let selection = match thread_id {
            Some(id) => Selection::Attached(self.thread_view_key(id)),
            None => Selection::Pending(
                self.app_server_backend_id
                    .unwrap_or_else(|| self.thread_views.selected_backend_id()),
            ),
        };
        self.thread_views.bind_current(selection);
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
