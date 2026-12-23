//! Dashboard for inspecting and managing the TUI's retained daemon tasks.
//! Search, rename, status filters and selection survive metadata refreshes.
//! The caller supplies rows in status, descending update time, and thread ID order.

#[path = "agent_center/mod.rs"]
pub(super) mod command_center;

#[path = "agents_overview_grouping.rs"]
mod grouping;

pub(super) use grouping::AgentsOverviewGrouping;
use grouping::WorkspaceGroups;
use grouping::model_name;

use super::agents_overview::AGENTS_OVERVIEW_VIEW_ID;
use super::agents_overview_details::AgentsOverviewDetails;
use super::agents_overview_discovery::HistorySearch;
use super::agents_overview_discovery::HistorySort;
use super::agents_overview_pins::PinTarget;
use crate::app_event::AgentsOverviewAction;
use crate::app_event::AppEvent;
use crate::app_event_sender::AppEventSender;
use crate::bottom_pane::BottomPaneView;
use crate::bottom_pane::CancellationEvent;
use crate::bottom_pane::TextArea;
use crate::bottom_pane::ViewCompletion;
use crate::key_hint::KeyBindingListExt;
use crate::key_hint::ShortcutHint;
use crate::key_hint::is_plain_text_key_event;
use crate::keymap::AgentsKeymap;
use crate::keymap::KeymapActionId;
use crate::keymap::KeymapContext;
use crate::keymap::KeymapContextSet;
use crate::keymap::ListAction;
use crate::keymap::ListKeymap;
use crate::keymap::RuntimeKeymap;
use crate::render::renderable::Renderable;
use crate::terminal_hyperlinks::HyperlinkLine;
use crate::terminal_hyperlinks::mark_buffer_hyperlinks;
use crate::terminal_hyperlinks::plain_hyperlink_lines;
use crate::terminal_hyperlinks::remap_wrapped_line;
use crate::terminal_hyperlinks::visible_lines;
use crate::thread_label::ThreadLabelStyle;
use codex_app_server_protocol::SessionSource;
use codex_app_server_protocol::Thread;
use codex_app_server_protocol::ThreadActiveFlag;
use codex_app_server_protocol::ThreadStatus;
use codex_protocol::ThreadId;
use codex_protocol::openai_models::ReasoningEffort;
use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyModifiers;
use itertools::Itertools;
use ratatui::buffer::Buffer;
use ratatui::layout::Constraint;
use ratatui::layout::Layout;
use ratatui::layout::Margin;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::style::Stylize;
use ratatui::text::Line;
use ratatui::text::Span;
use ratatui::widgets::Clear;
use ratatui::widgets::Paragraph;
use ratatui::widgets::Widget;
use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::time::Instant;
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(super) enum AgentsOverviewGroup {
    NeedsYou,
    Working,
    Ready,
    Finished,
}

impl AgentsOverviewGroup {
    pub(super) fn for_thread(thread: &Thread) -> Self {
        match &thread.status {
            ThreadStatus::Active { active_flags }
                if active_flags.contains(&ThreadActiveFlag::WaitingOnApproval)
                    || active_flags.contains(&ThreadActiveFlag::WaitingOnUserInput) =>
            {
                Self::NeedsYou
            }
            ThreadStatus::Active { .. } => Self::Working,
            ThreadStatus::Idle => Self::Ready,
            // A subagent failure ends its work without asking the user to act.
            ThreadStatus::SystemError if !is_subagent(thread) => Self::NeedsYou,
            ThreadStatus::SystemError | ThreadStatus::NotLoaded => Self::Finished,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::NeedsYou => "Needs input",
            Self::Working => "Working",
            Self::Ready => "Ready",
            Self::Finished => "Inactive",
        }
    }
}

fn is_subagent(thread: &Thread) -> bool {
    thread.parent_thread_id.is_some() || matches!(thread.source, SessionSource::SubAgent(_))
}

#[derive(Clone)]
pub(super) struct AgentsOverviewRow {
    pub(super) backend_id: Option<crate::backend_id::BackendId>,
    pub(super) pin_target: Option<PinTarget>,
    pub(super) label_style: ThreadLabelStyle,
    pub(super) search_id: Option<uuid::Uuid>,
    pub(super) archived: bool,
    pub(super) details: AgentsOverviewDetails,
    pub(super) thread: Thread,
    pub(super) thread_id: ThreadId,
    pub(super) group: AgentsOverviewGroup,
    pub(super) is_current: bool,
    pub(super) unread: bool,
    pub(super) has_voice: bool,
}

pub(super) fn display_title(thread: &Thread) -> &str {
    task_title(thread.name.as_deref().unwrap_or(&thread.preview))
}

fn task_title(title: &str) -> &str {
    title.trim().lines().next().unwrap_or("Untitled task")
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct AgentsOverviewProjectGroup {
    key: (PathBuf, PathBuf),
    heading: PathBuf,
}

impl AgentsOverviewProjectGroup {
    fn for_cwd(cwd: &Path, worktrees_enabled: bool) -> Self {
        if worktrees_enabled && let Some(identity) = codex_git_utils::repository_identity(cwd) {
            Self {
                key: (
                    identity.common_dir.into_path_buf(),
                    identity.relative_cwd.clone(),
                ),
                heading: identity.primary_root.as_path().join(identity.relative_cwd),
            }
        } else {
            Self {
                key: (cwd.to_path_buf(), PathBuf::new()),
                heading: cwd.to_path_buf(),
            }
        }
    }
}

pub(super) fn directory_group_key(cwd: &Path, worktrees_enabled: bool) -> PathBuf {
    worktrees_enabled
        .then(|| dunce::canonicalize(cwd).ok())
        .flatten()
        .unwrap_or_else(|| cwd.to_path_buf())
}

/// The item painted under the pointer, identified across task-list refreshes.
#[derive(Clone, Copy)]
enum RowTarget {
    Thread(ThreadId),
    Dot(usize),
    ShowMore,
}

#[derive(Clone, Copy)]
pub(super) struct OpeningTask {
    pub(super) thread_id: ThreadId,
    pub(super) started_at: Instant,
}

#[derive(Default)]
pub(super) struct AgentsOverviewViewState {
    filter_hits: Vec<(usize, Rect)>,
    workspace_groups: WorkspaceGroups,
    row_hits: Vec<(RowTarget, Rect)>,
    /// Tasks in the filtered list, including those outside the scroll viewport.
    pub(super) revealed_threads: Vec<crate::backend_id::ThreadKey>,
    // The two layout regions from the last frame. A key can switch views
    // and another can page the destination before the next frame.
    list_area: Rect,
    help_area: Rect,
    scroll: usize,
    scroll_area: Rect,
    scroll_limit: usize,
    short_page_starts: Vec<usize>,
    wheel_scrolled: bool,
    selection_offscreen: bool,
    list_width: u16,
    status_filter: usize,
    dot_slots: HashMap<String, usize>,
    help_top: Option<usize>,
    pub(super) input: TextArea,
    pub(super) vim_enabled: bool,
    pub(super) creating_worktree: bool,
    pub(super) refresh_failed: bool,
    pub(super) loading: bool,
    pub(super) initial_discovery_started_at: Option<Instant>,
    pub(super) has_more: bool,
    pub(super) opening_task: Option<OpeningTask>,
    show_more_selected: bool,
    pub(super) connection_notice: Option<&'static str>,
    /// Browse only while the server holds its lifecycle lock.
    pub(super) removal: Option<AgentsOverviewAction>,
    pub(super) server_version_notice: Option<String>,
    pub(super) search: String,
    pub(super) selected_search_thread: Option<ThreadId>,
    pub(super) search_sort: HistorySort,
    pub(super) history: Option<HistorySearch>,
    browse_selection: Option<ThreadId>,
    browse_dot_row: Option<usize>,
    searching: bool,
    pub(super) grouping: AgentsOverviewGrouping,
    pub(super) rename_target: Option<ThreadId>,
    // The picker can finish this retained view when it selects the already active session.
    pub(super) completion: Option<ViewCompletion>,
}

impl AgentsOverviewViewState {
    pub(super) fn finish_loading(&mut self) {
        self.loading = false;
        self.initial_discovery_started_at = None;
    }

    pub(super) fn set_rename_input(&mut self, text: &str, keymap: &RuntimeKeymap) {
        let mut input = TextArea::new_single_line();
        input.set_keymap_bindings(keymap);
        input.set_vim_enabled(self.vim_enabled);
        input.set_text_clearing_elements(text);
        input.set_cursor(input.text().len());
        input.enter_vim_insert_mode();
        self.input = input;
    }

    pub(super) fn effective_search_sort(&self) -> HistorySort {
        if self.search.is_empty() && self.search_sort == HistorySort::Relevance {
            HistorySort::Updated
        } else {
            self.search_sort
        }
    }

    pub(super) fn restart_history_search(&mut self) {
        self.history = (self.searching && self.connection_notice.is_none()).then(|| {
            let id = uuid::Uuid::new_v4();
            HistorySearch {
                id,
                scan_id: id,
                target: self.history.as_ref().map_or(10, |search| search.target),
                ..Default::default()
            }
        });
    }

    pub(super) fn finish_search(&mut self) {
        self.history = None;
        self.selected_search_thread = None;
        self.search.clear();
        self.searching = false;
    }

    fn includes_status(&self, group: AgentsOverviewGroup) -> bool {
        command_center::TASK_FILTERS[self.status_filter]
            .1
            .is_none_or(|filter| filter == group)
    }

    fn includes_row(&self, row: &AgentsOverviewRow) -> bool {
        row.search_id.is_none()
            || row.search_id == self.history.as_ref().map(|search| search.id)
            || self.rename_target == Some(row.thread_id)
    }

    fn more_available(&self) -> bool {
        self.history
            .as_ref()
            .map_or(self.has_more && !self.searching, |search| {
                search.cursor.has_more()
            })
    }

    fn task_actions_blocked(&self, needs_foreground: bool) -> bool {
        self.creating_worktree
            || self.removal.is_some()
            || (needs_foreground && self.connection_notice.is_some())
    }

    pub(super) fn editing_metadata(&self) -> bool {
        self.searching || self.rename_target.is_some()
    }
}
const DOT_SLOT_START: usize = usize::MAX - 1;

#[derive(Clone)]
pub(super) struct StartingTask {
    pub(super) name: String,
    pub(super) started_at: Instant,
    pub(super) cwd: PathBuf,
}

#[derive(Clone)]
pub(super) struct AgentsOverviewView {
    pub(super) dock_motion: Option<(crate::motion::MotionMode, crate::tui::FrameRequester)>,
    /// Only the draft's copy shows a starting task. It has no thread ID or actions yet.
    pub(super) starting_task: Option<StartingTask>,
    /// Some when shown beside the conversation. The value records keyboard focus.
    pub(super) dock_focused: Option<bool>,
    pub(super) hint_focus: crate::footer_hint::HintFocus,
    /// Stable across row refreshes, fresh each time the dock opens.
    pub(super) dock_id: Option<uuid::Uuid>,
    dot_rows: Vec<(usize, command_center::DotRow)>,
    pub(super) dot_notice: Option<&'static str>,
    use_theme_colors: bool,
    pub(super) rows: Vec<AgentsOverviewRow>,
    project_groups: Vec<AgentsOverviewProjectGroup>,
    directory_group_keys: Vec<PathBuf>,
    pub(super) pinned_thread_ranks: HashMap<ThreadId, usize>,
    pub(super) pin_action_pending: bool,
    pub(super) can_return_to_chat: bool,
    selected: usize,
    state: Arc<Mutex<AgentsOverviewViewState>>,
    app_event_tx: AppEventSender,
    keymap: ListKeymap,
    agents_keymap: AgentsKeymap,
    center_shortcut_keys: Vec<crate::key_hint::KeyBinding>,
    worktrees_enabled: bool,
    editor_keymap: RuntimeKeymap,
}

impl AgentsOverviewView {
    pub(super) fn new(
        rows: Vec<AgentsOverviewRow>,
        selected_thread_id: Option<ThreadId>,
        worktrees_enabled: bool,
        use_theme_colors: bool,
        app_event_tx: AppEventSender,
        keymap: RuntimeKeymap,
        state: Arc<Mutex<AgentsOverviewViewState>>,
    ) -> Self {
        let selected = state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .rename_target
            .and_then(|thread_id| rows.iter().position(|row| row.thread_id == thread_id))
            .or_else(|| {
                selected_thread_id.and_then(|id| rows.iter().position(|row| row.thread_id == id))
            })
            .or_else(|| rows.iter().position(|row| row.is_current))
            .or_else(|| rows.iter().position(|row| !row.archived))
            .unwrap_or(0);
        let (project_groups, directory_group_keys) =
            WorkspaceGroups::for_rows(&state, &rows, worktrees_enabled, &app_event_tx);
        let center_shortcut_keys = crate::keymap::keymap_action_ids()
            .filter(|action| matches!(action.context, KeymapContext::List | KeymapContext::Agents))
            .flat_map(|action| {
                crate::keymap::bindings_for_action(
                    &keymap,
                    action.context.config_name(),
                    action.action,
                )
                .unwrap_or_default()
                .iter()
                .copied()
            })
            .chain(keymap.chords.bindings.iter().filter_map(|binding| {
                matches!(
                    binding.action.context,
                    KeymapContext::List | KeymapContext::Agents
                )
                .then_some(binding.chord.prefix)
            }))
            .collect();
        {
            let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
            let vim_enabled = state.vim_enabled;
            if state.rename_target.is_some() {
                state.input.set_keymap_bindings(&keymap);
                if state.input.is_vim_enabled() != vim_enabled {
                    state.input.set_vim_enabled(vim_enabled);
                    state.input.enter_vim_insert_mode();
                }
            }
        }
        let mut view = Self {
            dock_motion: None,
            starting_task: None,
            dock_focused: None,
            hint_focus: crate::footer_hint::HintFocus::Active,
            dock_id: None,
            editor_keymap: keymap.clone(),
            use_theme_colors,
            rows,
            project_groups,
            directory_group_keys,
            pinned_thread_ranks: HashMap::new(),
            dot_rows: Vec::new(),
            dot_notice: None,
            pin_action_pending: false,
            can_return_to_chat: false,
            selected,
            state,
            app_event_tx,
            keymap: keymap.list.clone(),
            agents_keymap: keymap.agents.clone(),
            center_shortcut_keys,
            worktrees_enabled,
        };
        // Add Command Center aliases to this view's list, respecting remaps and chord prefixes.
        let workspace = KeymapContextSet::default().with_command_center_navigation();
        let keymap = &view.editor_keymap;
        for (action, bindings, ch) in [
            ("jump_top", &mut view.keymap.jump_top, 'g'),
            ("jump_bottom", &mut view.keymap.jump_bottom, 'G'),
        ] {
            let id = KeymapActionId {
                context: KeymapContext::List,
                action,
            };
            let key = KeyCode::Char(ch).into();
            if keymap.chords.configured_specs(id).is_none()
                && !view.center_shortcut_keys.is_pressed(key)
                && !keymap.has_single_binding(key, workspace)
                && !keymap.app.select_transcript.is_pressed(key)
            {
                let binding = crate::key_hint::KeyBinding::from_event(key);
                bindings.insert(0, binding);
                view.center_shortcut_keys.push(binding);
            }
        }
        if view.state().vim_enabled {
            view.keymap = view
                .keymap
                .with_vim_navigation(&keymap.vim_normal, &view.center_shortcut_keys);
            view.center_shortcut_keys.extend(&view.keymap.move_right);
        }
        if selected_thread_id.is_none() && view.state().show_more_selected {
            view.selected = usize::MAX;
        }
        view.state().completion = None;
        view.reconcile_command_center_selection();
        view
    }

    /// Follow a newly displayed task once its row arrives. Ordinary refreshes keep the browse position.
    pub(super) fn follow_changed_conversation(&mut self, previous: &Self) {
        let Some((index, current)) = self.rows.iter().enumerate().find(|(_, row)| row.is_current)
        else {
            return;
        };
        if !previous
            .rows
            .iter()
            .any(|row| row.is_current && row.thread_id == current.thread_id)
            && !self.owns_nested_input()
        {
            let visible = self.visible_indices();
            if !visible.contains(&index) {
                return;
            }
            self.selected = index;
            self.update_revealed_threads(&visible);
            let mut state = self.state();
            state.wheel_scrolled = false;
            state.show_more_selected = false;
        }
    }

    pub(super) fn select_first_ranked_match(&mut self, selected: Option<ThreadId>) {
        if self.dot_row(self.selected).is_some() {
            return;
        }
        let state = self.state();
        let Some(search) = &state.history else {
            return;
        };
        if state.effective_search_sort() != HistorySort::Relevance
            || state.show_more_selected
            || state.rename_target.is_some()
        {
            return;
        }
        if selected.is_some() && (search.loading || selected != search.initial_selection) {
            return;
        }
        drop(state);
        if let Some(&first) = self.selectable_indices().first() {
            self.selected = first;
        }
    }

    pub(super) fn thread_ids(&self) -> Vec<ThreadId> {
        self.rows.iter().map(|row| row.thread_id).collect()
    }

    /// Prioritize the highlight within the filtered list, before viewport clipping.
    pub(super) fn update_revealed_threads(&self, indices: &[usize]) {
        let selected = indices.contains(&self.selected).then_some(self.selected);
        self.state().revealed_threads = selected
            .iter()
            .chain(indices)
            .filter_map(|&index| self.rows.get(index))
            .filter(|row| !row.archived)
            .filter_map(|row| Some(row.backend_id?.thread(row.thread_id)))
            .unique()
            .collect();
    }

    pub(super) fn selection_after_removal(
        &self,
        removed: &std::collections::HashSet<ThreadId>,
    ) -> Option<ThreadId> {
        let visible = self.visible_indices();
        let position = visible.iter().position(|index| *index == self.selected)?;
        visible[position..]
            .iter()
            .chain(visible[..position].iter().rev())
            .map(|index| self.rows[*index].thread_id)
            .find(|id| !removed.contains(id))
    }

    fn title_style(&self, thread_id: ThreadId) -> Style {
        if self.use_theme_colors {
            Style::default().fg(crate::thread_color::thread_color(thread_id))
        } else {
            Style::default()
        }
    }

    fn state(&self) -> MutexGuard<'_, AgentsOverviewViewState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn selected_row(&self) -> Option<&AgentsOverviewRow> {
        self.rows
            .get(self.selected)
            .filter(|_| self.visible_indices().contains(&self.selected))
    }

    fn selected_active_row(&self) -> Option<&AgentsOverviewRow> {
        self.selected_row().filter(|row| !row.archived)
    }

    fn selected_pin_target(&self) -> Option<PinTarget> {
        self.selected_active_row()?
            .pin_target
            .filter(|_| !self.pin_action_pending)
    }

    fn move_selection(&mut self, forward: bool) {
        if self.state().rename_target.is_some() {
            return;
        }
        let visible = self.selectable_indices();
        if visible.is_empty() {
            return;
        }
        let current = visible
            .iter()
            .position(|index| *index == self.selected)
            .unwrap_or(0);
        self.selected = if forward {
            visible[(current + 1) % visible.len()]
        } else {
            visible[current.checked_sub(1).unwrap_or(visible.len() - 1)]
        };
        self.state().show_more_selected = self.selected == usize::MAX;
    }

    pub(super) fn load_search_matches(&self, additional: usize) {
        if self.state().history.is_none() {
            return;
        }
        let indices = self.visible_indices();
        let mut state = self.state();
        if state.more_available()
            && let Some(search) = &mut state.history
            && !search.loading
        {
            let visible = indices
                .iter()
                .filter(|&&i| !search.retained.contains(&self.rows[i].thread_id))
                .count();
            if additional > 0 {
                if !search.cursor.refresh_pins {
                    search.target = visible + additional;
                }
                search.failed = false;
            }
            if search.failed || (visible >= search.target && !search.cursor.refresh_pins) {
                return;
            }
            search.loading = true;
            self.app_event_tx.send(AppEvent::SearchAgentsOverview(
                search.scan_id,
                if search.cursor.refresh_pins {
                    0
                } else {
                    search.target - visible
                },
            ));
        }
    }

    fn activate(&mut self) {
        if self.selected == usize::MAX && self.state().searching {
            self.load_search_matches(/*additional*/ 10);
            return;
        }
        if self.activate_dot() {
            return;
        }

        if self.selected == usize::MAX && self.state().has_more {
            if !self.state().loading {
                self.state().loading = true;
                self.app_event_tx.send(AppEvent::ShowMoreAgentsOverview);
            }
            return;
        }
        let input = self.state().input.text().to_owned();
        if self.state().rename_target.is_some() && !input.trim().is_empty() {
            if let Some(row) = self.selected_active_row() {
                self.app_event_tx
                    .send(AppEvent::RenameAgentsOverviewThread {
                        thread_id: row.thread_id,
                        name: input.trim().to_string(),
                    });
            }
            self.state().rename_target = None;
            self.state().input.set_text_clearing_elements("");
            self.reconcile_command_center_selection();
        } else if let Some(row) = self
            .selected_row()
            .filter(|_| self.state().rename_target.is_none())
        {
            // Keep the query available while a backend switch or trust prompt is pending.
            if self.state().searching {
                self.state().selected_search_thread = Some(row.thread_id);
            }
            self.app_event_tx
                .send(AppEvent::SelectAgentsOverviewThread {
                    thread_id: row.thread_id,
                });
        }
    }

    fn edit_input(&mut self, edit: impl FnOnce(&mut String)) -> bool {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let searching = state.searching;
        if searching {
            state.wheel_scrolled = false;
            state.selected_search_thread = None;
            edit(&mut state.search);
            let starts = state
                .history
                .as_mut()
                .filter(|search| {
                    !search.failed
                        && search.archive_changes.is_empty()
                        && search.changed_receipts.is_empty()
                })
                .map(|search| std::mem::take(&mut search.starts));
            state.restart_history_search();
            if let (Some(search), Some(starts)) = (&mut state.history, starts) {
                search.starts = starts;
            }
        }
        drop(state);
        if searching {
            self.load_search_matches(/*additional*/ 10);
            self.state().show_more_selected = false;
            self.selected = self
                .selectable_indices()
                .first()
                .copied()
                .unwrap_or(usize::MAX);
            if let Some(search) = &mut self.state().history {
                search.initial_selection = self.rows.get(self.selected).map(|row| row.thread_id);
            }
        }
        true
    }

    fn status(row: &AgentsOverviewRow) -> (&'static str, Span<'static>) {
        match row.group {
            AgentsOverviewGroup::NeedsYou
                if row.thread.status == ThreadStatus::SystemError && !is_subagent(&row.thread) =>
            {
                ("Error", "!".red())
            }
            AgentsOverviewGroup::NeedsYou => ("Needs input", "●".red()),
            AgentsOverviewGroup::Working => ("Working", "●".green()),
            AgentsOverviewGroup::Ready => ("Ready", "○".cyan()),
            AgentsOverviewGroup::Finished => ("Inactive", "○".dim()),
        }
    }

    fn render_details(&self, area: Rect, buf: &mut Buffer) {
        let Some(row) = self.selected_row() else {
            return;
        };
        let (status, dot) = Self::status(row);
        let width = usize::from(area.width);
        let model = crate::line_truncation::truncate_line_with_ellipsis_if_overflow(
            Line::from(vec![
                "Model: ".dim(),
                model_name(&row.thread).to_string().into(),
            ]),
            width,
        );
        let reasoning = crate::line_truncation::truncate_line_with_ellipsis_if_overflow(
            Line::from(vec![
                "Reasoning: ".dim(),
                row.thread
                    .reasoning_effort
                    .as_ref()
                    .map_or("Unknown", ReasoningEffort::as_str)
                    .to_string()
                    .into(),
            ]),
            width,
        );
        let title = Line::from(Span::styled(
            display_title(&row.thread).to_owned(),
            self.title_style(row.thread_id).bold(),
        ));
        let mut lines = vec![
            Line::from("Task details".bold()),
            Line::default(),
            row.label_style.render(title, width),
            Line::from(vec![dot, " ".into(), status.into()]),
            Line::default(),
            model,
            reasoning,
            Line::default(),
            Line::from("Project".dim()),
            Line::from(row.thread.cwd.to_string()),
        ];
        lines.extend(row.details.usage_lines.clone());
        if let Some(branch) = row
            .thread
            .git_info
            .as_ref()
            .and_then(|git| git.branch.as_ref())
        {
            lines.push(Line::default());
            lines.push("Branch".dim().into());
            lines.push(branch.clone().into());
        }
        // Keep destinations attached to their text through wrapping and clipping.
        let wrap = |lines: Vec<HyperlinkLine>| {
            lines
                .into_iter()
                .flat_map(|line| {
                    let wrapped = crate::wrapping::word_wrap_lines([line.line.clone()], width);
                    remap_wrapped_line(&line, wrapped)
                })
                .collect::<Vec<_>>()
        };
        let preview = super::agents_overview_details::preview_markdown(
            row.details
                .latest_prompt
                .as_deref()
                .unwrap_or(&row.thread.preview),
        );
        let prompt_start = crate::wrapping::word_wrap_lines(lines.clone(), width).len();
        lines.extend([Line::default(), Line::from("Prompt".dim())]);
        let prompt = crate::markdown_render::render_markdown_lines_with_width_and_cwd(
            match preview.as_str() {
                "" => "No prompt available.",
                preview => preview,
            },
            Some(width),
            Some(row.thread.cwd.as_path()),
        );
        let mut prompt = wrap(prompt);
        if prompt.len() > 2 {
            prompt.truncate(2);
            prompt[1] = HyperlinkLine::new("…".dim().into());
        }
        let details_start = prompt_start;
        let mut lines = wrap(plain_hyperlink_lines(lines));
        lines.extend(prompt);
        if self.state().connection_notice.is_none() {
            let mut details = plain_hyperlink_lines(row.details.lines.clone());
            if let Some((message, cwd)) = &row.details.last_message {
                details.extend(plain_hyperlink_lines(vec![
                    Line::default(),
                    "Last message".dim().into(),
                ]));
                details.extend(
                    crate::markdown_render::render_markdown_lines_with_width_and_cwd(
                        &crate::markdown::normalize_markdown_for_rendering(message),
                        Some(width),
                        Some(cwd.as_path()),
                    ),
                );
            }
            let mut details = wrap(details);
            if !row.details.usage_lines.is_empty()
                && details.len() > usize::from(area.height).saturating_sub(lines.len())
            {
                // Activity and usage take precedence over repeating the original prompt.
                lines.truncate(prompt_start);
            }
            let available = usize::from(area.height).saturating_sub(lines.len());
            if details.len() > available {
                details.truncate(available);
                if let Some(last) = details.last_mut() {
                    *last = HyperlinkLine::new("…".dim().into());
                }
            }
            lines.splice(details_start..details_start, details);
        }
        Paragraph::new(visible_lines(lines.clone())).render(area, buf);
        mark_buffer_hyperlinks(buf, area, &lines, /*scroll_rows*/ 0);
    }
}

impl BottomPaneView for AgentsOverviewView {
    fn cancel_vim_count(&mut self) {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .input
            .cancel_vim_count();
    }

    fn main_screen(&self) -> Option<super::MainScreen> {
        Some(super::MainScreen {
            id: AGENTS_OVERVIEW_VIEW_ID,
            open: super::App::open_agents_overview,
        })
    }

    fn owns_nested_input(&self) -> bool {
        let state = self.state();
        state.editing_metadata()
            || state.help_top.is_some()
            || state.removal.is_some()
            || state.creating_worktree
    }

    fn selected_index(&self) -> Option<usize> {
        Some(self.selected)
    }

    fn keymap_contexts(&self) -> KeymapContextSet {
        let state = self.state();
        if state.rename_target.is_some() {
            let contexts = KeymapContextSet::new(state.input.keymap_context());
            if state.input.is_vim_operator_pending() {
                contexts
            } else {
                contexts
                    .with(KeymapContext::List)
                    .with(KeymapContext::Agents)
            }
        } else {
            KeymapContextSet::new(KeymapContext::List).with(KeymapContext::Agents)
        }
    }

    fn completion(&self) -> Option<ViewCompletion> {
        self.state().completion
    }

    fn is_complete(&self) -> bool {
        self.completion().is_some()
    }

    fn prefer_esc_to_handle_key_event(&self) -> bool {
        true
    }

    fn on_ctrl_c(&mut self) -> CancellationEvent {
        let mut state = self.state();
        if state.editing_metadata() {
            state.wheel_scrolled = false;
            let restore = state.searching.then_some(state.browse_selection);
            let dot_row = state.browse_dot_row.take();
            state.finish_search();
            state.rename_target = None;
            state.input.set_text_clearing_elements("");
            drop(state);
            if let Some(selected) = restore {
                self.selected = selected
                    .and_then(|id| self.rows.iter().position(|row| row.thread_id == id))
                    .or(dot_row)
                    .unwrap_or(usize::MAX);
                self.state().show_more_selected = self.selected == usize::MAX;
            }
            self.reconcile_command_center_selection();
            return CancellationEvent::Handled;
        }
        if state.removal.is_some() {
            return CancellationEvent::Handled;
        }
        CancellationEvent::NotHandled
    }

    fn handle_paste(&mut self, pasted: String) -> bool {
        if self.state().rename_target.is_some() {
            self.state()
                .input
                .insert_str(&crate::history_cell::sanitize_user_text(pasted.into()));
            return true;
        }
        if self.state().editing_metadata() {
            return self.edit_input(|input| {
                input.push_str(&crate::history_cell::sanitize_user_text(pasted.into()))
            });
        }
        false
    }

    fn handle_key_event(&mut self, key: KeyEvent) {
        let sender = self.app_event_tx.clone();
        self.handle_task_key(key, || {
            sender.send(AppEvent::GuardAgentsTaskKey(
                crate::key_hint::KeyBinding::from_event(key),
            ));
        });
    }
}

impl AgentsOverviewView {
    fn browse_while_blocked(&mut self, list_action: Option<ListAction>) -> bool {
        match list_action {
            Some(ListAction::MoveUp) => self.move_selection(/*forward*/ false),
            Some(ListAction::MoveDown) => self.move_selection(/*forward*/ true),
            Some(action @ (ListAction::PageUp | ListAction::PageDown)) => {
                self.page_selection(action)
            }
            Some(action @ (ListAction::JumpTop | ListAction::JumpBottom)) => {
                self.jump_selection(action)
            }
            _ => return false,
        }
        true
    }

    pub(super) fn handle_task_key(&mut self, mut key: KeyEvent, guard_key: impl FnOnce()) {
        // Terminals encode Shift-Tab as either BackTab or Tab with the shift modifier.
        if key.code == KeyCode::BackTab {
            key.code = KeyCode::Tab;
            key.modifiers.insert(KeyModifiers::SHIFT);
        }
        if key.kind == crossterm::event::KeyEventKind::Release {
            return;
        }
        if let Some(search) = &mut self.state().history {
            search.initial_selection = None;
        }
        self.follow_keyboard_selection();
        if self.rename_key(key) || self.command_center_key(key) {
            return;
        }
        if key.code == KeyCode::Backspace
            && self.state().editing_metadata()
            && key.modifiers.is_empty()
            && self.keymap.action_for(key).is_none()
        {
            self.edit_input(|input| {
                input.pop();
            });
            return;
        }
        if is_plain_text_key_event(key)
            && let KeyCode::Char(character) = key.code
            && self.state().editing_metadata()
        {
            self.edit_input(|input| input.push(character));
            return;
        }

        if self.agents_keymap.next_group.is_pressed(key) {
            self.select_section(command_center::SectionDirection::Next);
            return;
        }
        if self.agents_keymap.previous_group.is_pressed(key) {
            self.select_section(command_center::SectionDirection::Previous);
            return;
        }

        if self.agents_keymap.search.is_pressed(key) {
            let mut state = self.state();
            if state.rename_target.is_none() {
                if state.searching {
                    drop(state);
                    self.on_ctrl_c();
                    return;
                } else {
                    state.browse_selection = self.rows.get(self.selected).map(|row| row.thread_id);
                    state.browse_dot_row = self.dot_row(self.selected).map(|_| self.selected);
                    state.searching = true;
                    state.restart_history_search();
                }
            }
            drop(state);
            self.reconcile_command_center_selection();
            return;
        }

        // A task shortcut after wheeling the highlight out of sight first reveals
        // its target. Movement still follows the keyboard selection.
        let row_action = !self.agents_keymap.resume.is_pressed(key)
            && !self.agents_keymap.toggle_grouping.is_pressed(key);
        let hidden = row_action && self.state().selection_offscreen;
        let list_action = self
            .keymap
            .action_for(key)
            .filter(|_| !hidden || !self.editor_keymap.agents_binding_matches(key));
        let toggle_pin = row_action && self.agents_keymap.toggle_pin.is_pressed(key);
        let archive = row_action && self.agents_keymap.archive.is_pressed(key);
        if (hidden || self.state().task_actions_blocked(!toggle_pin && !archive))
            && list_action != Some(ListAction::Cancel)
        {
            if !self.browse_while_blocked(list_action) && hidden && self.dock_id.is_some() {
                guard_key();
            }
            return;
        }

        if self.agents_keymap.resume.is_pressed(key) {
            self.app_event_tx.send(AppEvent::OpenResumePicker);
            return;
        }
        if self.agents_keymap.toggle_grouping.is_pressed(key) {
            let mut state = self.state();
            state.grouping = match state.grouping {
                AgentsOverviewGrouping::Project => AgentsOverviewGrouping::Directory,
                AgentsOverviewGrouping::Directory => AgentsOverviewGrouping::Status,
                AgentsOverviewGrouping::Status => AgentsOverviewGrouping::Model,
                AgentsOverviewGrouping::Model => AgentsOverviewGrouping::Project,
            };
            if let Some(grouping) = state.grouping.persisted() {
                self.app_event_tx
                    .send(AppEvent::PersistAgentsOverviewGrouping(grouping));
            }
            return;
        }
        if toggle_pin {
            if let Some(target) = self.selected_pin_target() {
                let thread_id = self.rows[self.selected].thread_id;
                let pinned = !self.is_pinned(self.selected);
                self.pin_action_pending = true;
                self.app_event_tx.send(AppEvent::ToggleAgentsOverviewPin {
                    thread_id,
                    pinned,
                    target,
                });
            }
            return;
        }
        if self.agents_keymap.new_task.is_pressed(key) {
            self.app_event_tx.send(AppEvent::NewAgentsOverviewSession {
                backend_id: self.selected_row().and_then(|row| row.backend_id),
                cwd: self.selected_row().map(|row| row.thread.cwd.to_path_buf()),
            });
            return;
        }
        if self.agents_keymap.new_worktree.is_pressed(key) {
            if self.worktrees_enabled {
                self.app_event_tx.send(AppEvent::NewAgentsOverviewWorktree {
                    backend_id: self.selected_row().and_then(|row| row.backend_id),
                    cwd: self
                        .selected_row()
                        .and_then(|row| row.thread.cwd.to_inferred_abs_path()),
                });
            }
            return;
        }
        if self.agents_keymap.fork.is_pressed(key) {
            if let Some(row) = self.selected_active_row() {
                self.app_event_tx.send(AppEvent::ForkAgentsOverviewThread {
                    thread_id: row.thread_id,
                });
            }
            return;
        }
        if self.agents_keymap.rename.is_pressed(key) {
            if let Some(row) = self.selected_active_row() {
                let mut state = self.state();
                if state.rename_target.is_none() {
                    state.set_rename_input(
                        row.thread.name.as_deref().unwrap_or_default(),
                        &self.editor_keymap,
                    );
                    state.finish_search();
                    state.rename_target = Some(row.thread_id);
                }
            }
            return;
        }
        for (bindings, action) in [
            (&self.agents_keymap.archive, AgentsOverviewAction::Archive),
            (&self.agents_keymap.delete, AgentsOverviewAction::Delete),
        ] {
            if bindings.is_pressed(key) {
                if let Some(row) = self.selected_active_row() {
                    self.app_event_tx
                        .send(AppEvent::ConfirmAgentsOverviewAction {
                            thread_id: row.thread_id,
                            action,
                        });
                }
                return;
            }
        }
        if self.agents_keymap.hide.is_pressed(key) {
            if key.kind == crossterm::event::KeyEventKind::Repeat && self.state().vim_enabled {
                return;
            }
            if let Some(row) = self.selected_active_row() {
                let thread_id = row.thread_id;
                self.app_event_tx
                    .send(AppEvent::HideAgentsOverviewThread { thread_id });
            }
            return;
        }
        if self.agents_keymap.stop.is_pressed(key) {
            if let Some(row) = self.selected_active_row()
                && matches!(row.thread.status, ThreadStatus::Active { .. })
            {
                self.app_event_tx.send(AppEvent::StopAgentsOverviewThread {
                    thread_id: row.thread_id,
                });
            }
            return;
        }

        if let Some(action) = list_action {
            if self.state().rename_target.is_some()
                && matches!(action, ListAction::JumpTop | ListAction::JumpBottom)
            {
                return;
            }
            match action {
                ListAction::MoveUp => self.move_selection(/*forward*/ false),
                ListAction::MoveDown => self.move_selection(/*forward*/ true),
                ListAction::JumpTop | ListAction::JumpBottom => self.jump_selection(action),
                ListAction::Accept => self.activate(),
                ListAction::Cancel => {
                    if matches!(self.on_ctrl_c(), CancellationEvent::NotHandled)
                        && self.can_return_to_chat
                    {
                        self.state().completion = Some(ViewCompletion::Cancelled);
                    }
                }
                ListAction::PageUp | ListAction::PageDown => {
                    self.page_selection(action);
                }
                ListAction::MoveRight if !self.state().editing_metadata() => {
                    if self.editor_keymap.list.action_for(key).is_none()
                        && (self.selected_row().is_some() || self.dot_row(self.selected).is_some())
                    {
                        guard_key();
                    }
                    self.activate();
                }
                ListAction::MoveLeft | ListAction::MoveRight => {}
            }
        } else if key.code == KeyCode::Backspace {
            self.edit_input(|input| {
                input.pop();
            });
        }
    }
}
