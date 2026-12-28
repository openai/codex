use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use crate::app_server_session::AppServerSession;
use crate::app_server_session::unread_revision;
use crate::backend_id::BackendId;
use crate::clipboard_paste::normalize_pasted_search_query;
use crate::clock_format::ClockFormat;
use crate::color::blend;
use crate::color::is_light;
use crate::key_hint::KeyBindingListExt;
use crate::key_hint::is_plain_text_key_event;
use crate::keymap::ListAction;
use crate::keymap::RuntimeKeymap;
use crate::legacy_core::config::Config;
use crate::legacy_core::config::edit::ConfigEditsBuilder;
use crate::markdown_render::render_streaming_markdown_lines_with_width_and_cwd as render_assistant;
use crate::pager_overlay::Overlay;
use crate::pager_overlay::TranscriptOverlay;
use crate::status::format_directory_display;
use crate::style::footer_hint_label_style;
use crate::style::readable_color_on;
use crate::style::secondary_text_style;
use crate::terminal_palette::best_color;
use crate::terminal_palette::default_bg;
use crate::text_formatting::truncate_text;
use crate::thread_label::ThreadLabelStyle;
use crate::thread_transcript::RawReasoningVisibility;
use crate::thread_transcript::TranscriptCells;
use crate::thread_transcript::load_session_transcript;
use crate::tui::FrameRequester;
use crate::tui::Tui;
use crate::tui::TuiEvent;
use crate::wrapping::RtOptions;
use crate::wrapping::adaptive_wrap_lines;
use chrono::DateTime;
use chrono::Utc;
use codex_app_server_client::AppServerRequestHandle;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::RequestId;
use codex_app_server_protocol::Thread;
use codex_app_server_protocol::ThreadArchiveParams;
use codex_app_server_protocol::ThreadArchiveResponse;
use codex_app_server_protocol::ThreadHistoryMode;
use codex_app_server_protocol::ThreadListCwdFilter;
use codex_app_server_protocol::ThreadListParams;
use codex_app_server_protocol::ThreadSortKey;
use codex_app_server_protocol::ThreadUnarchiveParams;
use codex_app_server_protocol::ThreadUnarchiveResponse;
use codex_config::types::SessionPickerViewMode;
use codex_protocol::ThreadId;
use codex_utils_path as path_utils;
use color_eyre::eyre::Result;
use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyEventKind;
use crossterm::event::KeyModifiers;
use ratatui::layout::Rect;
use ratatui::layout::Size;
use ratatui::style::Color;
use ratatui::style::Style;
use ratatui::style::Styled as _;
use ratatui::style::Stylize as _;
use ratatui::text::Line;
use ratatui::text::Span;
use ratatui::widgets::Clear;
use ratatui::widgets::Widget;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::UnboundedReceiverStream;
use tracing::warn;
use unicode_width::UnicodeWidthStr;
use uuid::Uuid;

mod archive;
mod catalog;
mod layout;
mod page_loading;
mod sources;

#[cfg(test)]
#[path = "resume_picker_color_tests.rs"]
mod color_tests;

#[cfg(test)]
#[path = "resume_picker_pagination_error_tests.rs"]
mod pagination_error_tests;

use page_loading::PageCwdFilter;
use page_loading::PageLoadMode;
use page_loading::PaginationState;

#[path = "resume_picker_transcript_preview.rs"]
mod transcript_preview;

pub(crate) use transcript_preview::load_transcript_preview;

const PAGE_SIZE: usize = 25;
const LOAD_NEAR_THRESHOLD: usize = 5;
const SESSION_META_INDENT_WIDTH: usize = 2;
const SESSION_META_DATE_WIDTH: usize = 12;
const SESSION_META_FIELD_GAP_WIDTH: usize = 2;
const SESSION_META_MIN_CWD_WIDTH: usize = 30;
const SESSION_META_MAX_CWD_WIDTH: usize = 72;
const SESSION_META_BRANCH_ICON: &str = "";
const SESSION_META_CWD_ICON: &str = "⌁";
const FOOTER_COMPACT_BREAKPOINT: u16 = 120;
const FOOTER_HINT_LEFT_PADDING: usize = 1;
const FOOTER_HINT_GAP: usize = 3;
const PICKER_LIST_HORIZONTAL_INSET: u16 = 4;

#[derive(Debug, Clone)]
pub struct SessionTarget {
    /// Logical owner of the native thread ID, retained across connection replacement.
    pub(crate) backend_id: crate::backend_id::BackendId,
    pub path: Option<PathBuf>,
    pub thread_id: ThreadId,
    /// Working directory reported by `thread/list` or `thread/read` at selection time.
    pub cwd: Option<PathBuf>,
    /// History mode observed during selection, if the server provided one.
    pub history_mode: Option<ThreadHistoryMode>,
}

impl SessionTarget {
    pub(crate) fn ensure_backend(&self, backend_id: crate::backend_id::BackendId) -> Result<()> {
        color_eyre::eyre::ensure!(
            self.backend_id == backend_id,
            crate::backend_id::FOREIGN_SESSION
        );
        Ok(())
    }

    pub fn display_label(&self) -> String {
        self.path
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| format!("thread {}", self.thread_id))
    }
}

#[derive(Debug, Clone)]
pub enum SessionSelection {
    StartFresh,
    AgentsOverview,
    Resume(SessionTarget),
    Fork(SessionTarget),
    Exit,
}

#[derive(Clone, Copy, Debug)]
pub enum SessionPickerAction {
    Resume,
    Fork,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionPickerLaunchContext {
    Startup,
    ExistingSession {
        current_thread_id: Option<(BackendId, ThreadId)>,
    },
}

impl SessionPickerAction {
    fn title(self) -> &'static str {
        match self {
            SessionPickerAction::Resume => "Resume a previous session",
            SessionPickerAction::Fork => "Fork a previous session",
        }
    }

    fn action_label(self) -> &'static str {
        match self {
            SessionPickerAction::Resume => "resume",
            SessionPickerAction::Fork => "fork",
        }
    }

    fn selection(self, target_session: SessionTarget) -> SessionSelection {
        match self {
            SessionPickerAction::Resume => SessionSelection::Resume(target_session),
            SessionPickerAction::Fork => SessionSelection::Fork(target_session),
        }
    }
}

#[derive(Clone)]
struct PageLoadRequest {
    filter_owner: BackendId,
    cursor: Option<PageCursor>,
    request_token: usize,
    listing_token: usize,
    search_token: Option<usize>,
    mode: PageLoadMode,
    filter_mode: SessionFilterMode,
    cwd_filter: Option<PathBuf>,
    status: SessionStatus,
    provider_filter: ProviderFilter,
    sort_key: ThreadSortKey,
}

enum PickerLoadRequest {
    Acknowledge {
        backend_id: crate::backend_id::BackendId,
        thread_id: ThreadId,
        revision: String,
    },
    Page(PageLoadRequest),
    Preview {
        backend_id: crate::backend_id::BackendId,
        thread_id: ThreadId,
    },
    Transcript {
        backend_id: crate::backend_id::BackendId,
        thread_id: ThreadId,
        cancellation: oneshot::Receiver<()>,
    },
    Archive {
        backend_id: crate::backend_id::BackendId,
        thread_id: ThreadId,
    },
    Unarchive {
        backend_id: crate::backend_id::BackendId,
        thread_id: ThreadId,
    },
}

#[derive(Clone)]
enum ProviderFilter {
    // Omit the filter and let the server use its default provider.
    Any,
    // Explicitly include threads from every provider.
    All,
    MatchDefault(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SessionFilterMode {
    Cwd,
    Repo,
    All,
}

impl SessionFilterMode {
    fn from_show_all(show_all: bool, filter_cwd: Option<&Path>) -> Self {
        if show_all || filter_cwd.is_none() {
            Self::All
        } else {
            Self::Cwd
        }
    }

    fn change(
        self,
        direction: ToolbarValueDirection,
        filter_cwd: Option<&Path>,
        repo_filter_available: bool,
    ) -> Self {
        match (self, direction) {
            (Self::Cwd, ToolbarValueDirection::Next) if repo_filter_available => Self::Repo,
            (Self::Cwd, ToolbarValueDirection::Next | ToolbarValueDirection::Previous)
            | (Self::Repo, ToolbarValueDirection::Next) => Self::All,
            (Self::Repo, ToolbarValueDirection::Previous) => Self::Cwd,
            (Self::All, ToolbarValueDirection::Previous) if repo_filter_available => Self::Repo,
            (Self::All, _) if filter_cwd.is_some() => Self::Cwd,
            (Self::All, _) => Self::All,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SessionStatus {
    Active,
    Archived,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ToolbarControl {
    Filter,
    Status,
    Sort,
}

enum ToolbarValueDirection {
    Previous,
    Next,
}

impl ToolbarControl {
    fn previous(self, action: SessionPickerAction) -> Self {
        match self {
            Self::Filter => Self::Sort,
            Self::Status => Self::Filter,
            Self::Sort if matches!(action, SessionPickerAction::Resume) => Self::Status,
            Self::Sort => Self::Filter,
        }
    }

    fn next(self, action: SessionPickerAction) -> Self {
        match self {
            Self::Filter if matches!(action, SessionPickerAction::Resume) => Self::Status,
            Self::Filter | Self::Status => Self::Sort,
            Self::Sort => Self::Filter,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SessionListDensity {
    Comfortable,
    Dense,
}

impl SessionListDensity {
    fn toggle(self) -> Self {
        match self {
            Self::Comfortable => Self::Dense,
            Self::Dense => Self::Comfortable,
        }
    }
}

impl From<SessionPickerViewMode> for SessionListDensity {
    fn from(mode: SessionPickerViewMode) -> Self {
        match mode {
            SessionPickerViewMode::Comfortable => Self::Comfortable,
            SessionPickerViewMode::Dense => Self::Dense,
        }
    }
}

impl From<SessionListDensity> for SessionPickerViewMode {
    fn from(density: SessionListDensity) -> Self {
        match density {
            SessionListDensity::Comfortable => Self::Comfortable,
            SessionListDensity::Dense => Self::Dense,
        }
    }
}

type PickerLoader = Arc<dyn Fn(PickerLoadRequest) + Send + Sync>;

struct PickerBackground {
    loader: PickerLoader,
    task: tokio::task::JoinHandle<()>,
}

enum BackgroundEvent {
    Acknowledged {
        backend_id: crate::backend_id::BackendId,
        thread_id: ThreadId,
        revision: Option<String>,
    },
    PartialPage {
        listing_token: usize,
        page: PickerPage,
    },
    SourceError {
        listing_token: usize,
        next_cursor: Option<PageCursor>,
    },
    Page {
        request_token: usize,
        search_token: Option<usize>,
        mode: PageLoadMode,
        page: std::io::Result<PickerPage>,
    },
    Preview {
        backend_id: BackendId,
        thread_id: ThreadId,
        preview: std::io::Result<Vec<TranscriptPreviewLine>>,
    },
    Transcript {
        backend_id: crate::backend_id::BackendId,
        thread_id: ThreadId,
        transcript: std::io::Result<LoadedTranscript>,
    },
    Archive {
        backend_id: BackendId,
        thread_id: ThreadId,
        result: std::io::Result<()>,
    },
    Unarchive {
        thread_id: ThreadId,
        result: std::io::Result<SessionTarget>,
    },
}

#[derive(Clone)]
enum PageCursor {
    AppServer(String),
    Catalog,
    SourcesPending,
}

pub(crate) struct ResumePickerAppServers {
    ordered: Vec<AppServerSession>,
    displayed_owner: crate::backend_id::BackendId,
    pub(crate) pending_archives: HashMap<BackendId, Vec<futures::future::BoxFuture<'static, ()>>>,
}

impl ResumePickerAppServers {
    pub(crate) fn new(
        ordered: Vec<AppServerSession>,
        displayed_owner: crate::backend_id::BackendId,
    ) -> Self {
        assert!(
            ordered
                .iter()
                .any(|session| session.backend_id() == displayed_owner)
        );
        Self {
            ordered,
            displayed_owner,
            pending_archives: HashMap::new(),
        }
    }

    fn singleton(session: AppServerSession) -> Self {
        let displayed_owner = session.backend_id();
        Self::new(vec![session], displayed_owner)
    }
}

struct AppServerPickerBackend {
    pending_archives: Vec<futures::future::BoxFuture<'static, ()>>,
    uses_remote_filesystem: bool,
    session: AppServerSession,
    archive_request_handle: AppServerRequestHandle,
    include_non_interactive: bool,
    raw_reasoning_visibility: RawReasoningVisibility,
    config: Option<Config>,
}

fn resume_picker_backends(
    uses_remote_filesystem: bool,
    config: &Config,
    include_non_interactive: bool,
    mut app_servers: ResumePickerAppServers,
) -> (Vec<AppServerPickerBackend>, crate::backend_id::BackendId) {
    let displayed_owner = app_servers.displayed_owner;
    let backends = app_servers
        .ordered
        .into_iter()
        .map(|session| AppServerPickerBackend {
            pending_archives: app_servers
                .pending_archives
                .remove(&session.backend_id())
                .unwrap_or_default(),
            uses_remote_filesystem: uses_remote_filesystem || session.uses_remote_workspace(),
            archive_request_handle: session.request_handle(),
            config: (!session.uses_remote_workspace()).then(|| config.clone()),
            session,
            include_non_interactive,
            raw_reasoning_visibility: raw_reasoning_visibility(config),
        })
        .collect();
    (backends, displayed_owner)
}

struct PickerPage {
    rows: Vec<Row>,
    read_states: HashMap<String, codex_app_server_protocol::ThreadReadState>,
    history_modes: HashMap<ThreadId, ThreadHistoryMode>,
    next_cursor: Option<PageCursor>,
    num_scanned_files: usize,
    reached_scan_cap: bool,
}

#[derive(Clone)]
struct SessionPickerViewPersistence {
    codex_home: PathBuf,
}

struct SessionPickerRunOptions {
    backend_id: crate::backend_id::BackendId,
    cloud_backends: HashSet<BackendId>,
    use_theme_colors: bool,
    copy_on_select: bool,
    copy_on_select_clear_selection: bool,
    mouse_scroll_speed: f64,
    show_all: bool,
    filter_cwd: Option<PathBuf>,
    local_filter_cwd: Option<PathBuf>,
    action: SessionPickerAction,
    launch_context: SessionPickerLaunchContext,
    provider_filter: ProviderFilter,
    initial_density: SessionListDensity,
    view_persistence: Option<SessionPickerViewPersistence>,
    keymap: RuntimeKeymap,
    initial_page_mode: PageLoadMode,
}

/// Interactive session picker that lists app-server threads with simple search,
/// lazy transcript previews, and pagination.
///
/// Sessions render as compact multi-line records with stable metadata first and
/// the conversation preview last. Users can focus the toolbar controls with
/// Tab, change the focused control with the arrow keys, and expand the
/// selected session with Ctrl+E to load recent transcript context on demand.
///
/// Sessions are loaded on-demand via cursor-based pagination. The backend
/// `thread/list` API returns pages ordered by the selected sort key, and the
/// picker deduplicates across pages to handle overlapping windows when new
/// sessions appear during pagination.
///
/// Filtering happens in two layers:
/// 1. Provider, source, and eligible working-directory filtering at the backend.
/// 2. Typed search filtering over loaded rows in the picker.
pub async fn run_resume_picker_with_app_server(
    uses_remote_filesystem: bool,
    tui: &mut Tui,
    config: &Config,
    local_settings: &crate::local_settings::LocalSettings,
    show_all: bool,
    include_non_interactive: bool,
    app_server: AppServerSession,
) -> Result<SessionSelection> {
    run_resume_picker_with_app_servers(
        uses_remote_filesystem,
        tui,
        config,
        local_settings,
        show_all,
        include_non_interactive,
        ResumePickerAppServers::singleton(app_server),
    )
    .await
}

pub(crate) async fn run_resume_picker_with_app_servers(
    uses_remote_filesystem: bool,
    tui: &mut Tui,
    config: &Config,
    local_settings: &crate::local_settings::LocalSettings,
    show_all: bool,
    include_non_interactive: bool,
    app_servers: ResumePickerAppServers,
) -> Result<SessionSelection> {
    let (backends, displayed_owner) = resume_picker_backends(
        uses_remote_filesystem,
        config,
        include_non_interactive,
        app_servers,
    );
    run_resume_picker_with_launch_context(
        tui,
        config.cwd.as_path(),
        local_settings,
        show_all,
        backends,
        displayed_owner,
        SessionPickerLaunchContext::Startup,
    )
    .await
}

pub(crate) async fn run_resume_picker_from_existing_session_with_app_servers(
    uses_remote_environment: bool,
    tui: &mut Tui,
    config: &Config,
    local_settings: &crate::local_settings::LocalSettings,
    host_cwd: Option<&Path>,
    app_servers: ResumePickerAppServers,
    current_thread_id: Option<ThreadId>,
) -> Result<SessionSelection> {
    let (backends, displayed_owner) = resume_picker_backends(
        uses_remote_environment,
        config,
        /*include_non_interactive*/ false,
        app_servers,
    );
    // Directory filters use the host project even when the displayed thread
    // belongs to Cloud. Keep the actual thread owner for the archive guard.
    let (filter_owner, cwd) = if let Some(cwd) = host_cwd
        && let Some(local) = backends
            .iter()
            .find(|backend| !backend.uses_remote_filesystem)
    {
        (local.session.backend_id(), cwd)
    } else {
        (displayed_owner, config.cwd.as_path())
    };
    run_resume_picker_with_launch_context(
        tui,
        cwd,
        local_settings,
        /*show_all*/ false,
        backends,
        filter_owner,
        SessionPickerLaunchContext::ExistingSession {
            current_thread_id: current_thread_id.map(|id| (displayed_owner, id)),
        },
    )
    .await
}

async fn run_resume_picker_with_launch_context(
    tui: &mut Tui,
    cwd: &Path,
    local_settings: &crate::local_settings::LocalSettings,
    show_all: bool,
    app_servers: Vec<AppServerPickerBackend>,
    filter_owner: BackendId,
    launch_context: SessionPickerLaunchContext,
) -> Result<SessionSelection> {
    let has_multiple_backends = app_servers.len() > 1;
    let Some(app_server) = app_servers
        .iter()
        .find(|backend| backend.session.backend_id() == filter_owner)
    else {
        unreachable!("filter owner must belong to the resume picker's nonempty backend set");
    };
    let (bg_tx, bg_rx) = mpsc::unbounded_channel();
    let uses_remote_workspace = app_server.session.uses_remote_workspace();
    let cwd_filter = picker_cwd_filter(
        cwd,
        /*show_all*/ false,
        uses_remote_workspace,
        app_server.session.remote_cwd_override(),
    );
    let local_filter_cwd = local_picker_cwd_filter(&cwd_filter, app_server.uses_remote_filesystem);
    let provider_filter = ProviderFilter::All;
    let runtime_keymap = picker_runtime_keymap(local_settings)?;
    let options = SessionPickerRunOptions {
        backend_id: app_server.session.backend_id(),
        cloud_backends: app_servers
            .iter()
            .map(|backend| &backend.session)
            .filter(|session| session.thread_params_mode() == crate::ThreadParamsMode::Cloud)
            .map(AppServerSession::backend_id)
            .collect(),
        use_theme_colors: local_settings.tui.status_line_use_colors,
        copy_on_select: local_settings.copy_on_select(),
        copy_on_select_clear_selection: local_settings.tui.copy_on_select_clear_selection,
        mouse_scroll_speed: local_settings.tui.mouse_scroll_speed.unwrap_or(1.0),
        show_all,
        filter_cwd: cwd_filter,
        local_filter_cwd,
        action: SessionPickerAction::Resume,
        launch_context,
        provider_filter,
        initial_density: SessionListDensity::from(
            local_settings.tui.session_picker_view.unwrap_or_default(),
        ),
        view_persistence: Some(SessionPickerViewPersistence {
            codex_home: local_settings.codex_home.to_path_buf(),
        }),
        keymap: runtime_keymap,
        initial_page_mode: if uses_remote_workspace || has_multiple_backends {
            PageLoadMode::StoreDefault
        } else {
            PageLoadMode::StateDbOnly
        },
    };
    run_session_picker_with_loader(
        tui,
        options,
        spawn_app_server_page_loaders(app_servers, bg_tx),
        bg_rx,
    )
    .await
}

pub async fn run_fork_picker_with_app_server(
    uses_remote_filesystem: bool,
    tui: &mut Tui,
    config: &Config,
    local_settings: &crate::local_settings::LocalSettings,
    show_all: bool,
    app_server: AppServerSession,
) -> Result<SessionSelection> {
    let archive_request_handle = app_server.request_handle();
    let (bg_tx, bg_rx) = mpsc::unbounded_channel();
    let uses_remote_workspace = app_server.uses_remote_workspace();
    let cwd_filter = picker_cwd_filter(
        config.cwd.as_path(),
        /*show_all*/ false,
        uses_remote_workspace,
        app_server.remote_cwd_override(),
    );
    let local_filter_cwd = local_picker_cwd_filter(&cwd_filter, uses_remote_filesystem);
    let provider_filter = picker_provider_filter(config, &app_server).await?;
    let runtime_keymap = picker_runtime_keymap(local_settings)?;
    let options = SessionPickerRunOptions {
        backend_id: app_server.backend_id(),
        cloud_backends: (app_server.thread_params_mode() == crate::ThreadParamsMode::Cloud)
            .then(|| app_server.backend_id())
            .into_iter()
            .collect(),
        use_theme_colors: local_settings.tui.status_line_use_colors,
        copy_on_select: local_settings.copy_on_select(),
        copy_on_select_clear_selection: local_settings.tui.copy_on_select_clear_selection,
        mouse_scroll_speed: local_settings.tui.mouse_scroll_speed.unwrap_or(1.0),
        show_all,
        filter_cwd: cwd_filter,
        local_filter_cwd,
        action: SessionPickerAction::Fork,
        launch_context: SessionPickerLaunchContext::Startup,
        provider_filter,
        initial_density: SessionListDensity::from(
            local_settings.tui.session_picker_view.unwrap_or_default(),
        ),
        view_persistence: Some(SessionPickerViewPersistence {
            codex_home: local_settings.codex_home.to_path_buf(),
        }),
        keymap: runtime_keymap,
        initial_page_mode: if uses_remote_workspace {
            PageLoadMode::StoreDefault
        } else {
            PageLoadMode::StateDbOnly
        },
    };
    run_session_picker_with_loader(
        tui,
        options,
        spawn_app_server_page_loader(
            uses_remote_filesystem,
            app_server,
            archive_request_handle,
            /*include_non_interactive*/ false,
            raw_reasoning_visibility(config),
            (!uses_remote_workspace).then(|| config.clone()),
            bg_tx,
        ),
        bg_rx,
    )
    .await
}

async fn run_session_picker_with_loader(
    tui: &mut Tui,
    options: SessionPickerRunOptions,
    background: PickerBackground,
    bg_rx: mpsc::UnboundedReceiver<BackgroundEvent>,
) -> Result<SessionSelection> {
    let PickerBackground { loader, task } = background;
    let result = run_session_picker_event_loop(tui, options, loader, bg_rx).await;

    drop(task);
    result
}

async fn run_session_picker_event_loop(
    tui: &mut Tui,
    options: SessionPickerRunOptions,
    picker_loader: PickerLoader,
    bg_rx: mpsc::UnboundedReceiver<BackgroundEvent>,
) -> Result<SessionSelection> {
    let (repo_filter_tx, repo_filter_rx) = mpsc::unbounded_channel();
    if let Some(cwd) = options.local_filter_cwd.clone() {
        tokio::task::spawn_blocking(move || {
            let _ = repo_filter_tx.send(local_repo_filter_available(&cwd));
        });
    }
    let alt = AltScreenGuard::enter(tui);
    let mut state = PickerState::new(
        options.backend_id,
        alt.tui.frame_requester(),
        picker_loader,
        options.provider_filter,
        options.show_all,
        options.local_filter_cwd.clone(),
        options.action,
    );
    state.cloud_backends = options.cloud_backends;
    state.filter_mode =
        SessionFilterMode::from_show_all(options.show_all, options.filter_cwd.as_deref());
    state.filter_cwd = options.filter_cwd;
    state.local_filter_cwd = options.local_filter_cwd;
    state.use_theme_colors = options.use_theme_colors;
    state.copy_on_select = options.copy_on_select;
    state.copy_on_select_clear_selection = options.copy_on_select_clear_selection;
    state.mouse_scroll_speed = options.mouse_scroll_speed;
    state.bidi_layout = alt.tui.terminal.bidi_layout;
    state.density = options.initial_density;
    state.view_persistence = options.view_persistence;
    state.keymap = options.keymap;
    state.launch_context = options.launch_context;
    state.initial_page_mode = options.initial_page_mode;
    state.start_initial_load();
    state.request_frame();

    if let Ok(size) = alt.tui.terminal.size() {
        let list_height = usize::from(layout::areas(Rect::from(size)).list.height);
        state.update_viewport(list_height, list_viewport_width(size.width));
        state.ensure_minimum_rows_for_view(list_height);
    }
    draw_picker(alt.tui, &state, alt.tui.terminal.last_known_screen_size)?;
    if state.launch_context == SessionPickerLaunchContext::Startup {
        alt.tui.discard_pending_input_before_interactive_screen()?;
    }
    let mut tui_events = alt.tui.event_stream().fuse();
    let mut background_events = UnboundedReceiverStream::new(bg_rx).fuse();
    let mut repo_filter_events = UnboundedReceiverStream::new(repo_filter_rx).fuse();

    loop {
        tokio::select! {
            Some(ev) = tui_events.next() => {
                #[cfg(unix)]
                if let Some(message) = alt.tui.event_broker.take_suspend_timeout_message() {
                    state.inline_error = Some(message.into());
                }
                alt.tui.clipboard.poll();
                let screen_size = alt.tui.screen_size_for_event(&ev)?;
                if alt.tui.dismiss_shortcut_on_input(&ev, &mut state.chord_matcher) { continue; }
                let ev = if let TuiEvent::Key(key) = ev {
                    let Some(key) = state.route_key_chord(key) else {
                        continue;
                    };
                    TuiEvent::Key(key)
                } else {
                    ev
                };
                if state.overlay.is_some() {
                    state.handle_overlay_event(alt.tui, ev)?;
                    continue;
                }
                match ev {
                    TuiEvent::Key(key) => {
                        if matches!(key.kind, KeyEventKind::Release) {
                            continue;
                        }
                        if let Some(sel) = state.handle_key(key).await? {
                            return Ok(sel);
                        }
                    }
                    TuiEvent::Paste(pasted) => {
                        state.handle_paste(pasted);
                    }
                    TuiEvent::Draw | TuiEvent::Resume | TuiEvent::Resize(_) | TuiEvent::FocusGained => {
                        let list_width = list_viewport_width(screen_size.width);
                        let list_height =
                            usize::from(layout::areas(Rect::from(screen_size)).list.height);
                        state.update_viewport(list_height, list_width);
                        state.ensure_minimum_rows_for_view(list_height);
                        draw_picker(alt.tui, &state, screen_size)?;
                        if state.note_transcript_loading_frame_drawn() {
                            state.open_pending_transcript_if_ready();
                        }
                    }
                    TuiEvent::FocusLost | TuiEvent::Mouse(_) => {}
                }
            }
            Some(event) = background_events.next() => {
                if let Some(selection) = state.handle_background_event(event).await? {
                    return Ok(selection);
                }
            }
            Some(available) = repo_filter_events.next() => {
                state.set_repo_filter_available(available);
            }
            else => break,
        }
    }

    // Fallback – treat as cancel/new
    Ok(SessionSelection::StartFresh)
}

fn raw_reasoning_visibility(config: &Config) -> RawReasoningVisibility {
    if config.show_raw_agent_reasoning {
        RawReasoningVisibility::Visible
    } else {
        RawReasoningVisibility::Hidden
    }
}

fn local_picker_cwd_filter(
    cwd_filter: &Option<PathBuf>,
    uses_remote_filesystem: bool,
) -> Option<PathBuf> {
    if uses_remote_filesystem {
        None
    } else {
        cwd_filter.clone()
    }
}

async fn picker_provider_filter(
    config: &Config,
    app_server: &AppServerSession,
) -> Result<ProviderFilter> {
    Ok(app_server
        .history_model_provider(config)
        .await?
        .map_or(ProviderFilter::Any, ProviderFilter::MatchDefault))
}

fn picker_runtime_keymap(config: &crate::local_settings::LocalSettings) -> Result<RuntimeKeymap> {
    RuntimeKeymap::from_config(&config.tui.keymap)
        .map_err(|err| color_eyre::eyre::eyre!("invalid keymap configuration: {err}"))
}

fn picker_cwd_filter(
    config_cwd: &Path,
    show_all: bool,
    uses_remote_workspace: bool,
    remote_cwd_override: Option<&Path>,
) -> Option<PathBuf> {
    if show_all {
        None
    } else if uses_remote_workspace {
        remote_cwd_override.map(Path::to_path_buf)
    } else {
        Some(config_cwd.to_path_buf())
    }
}

fn spawn_app_server_page_loader(
    uses_remote_filesystem: bool,
    app_server: AppServerSession,
    archive_request_handle: AppServerRequestHandle,
    include_non_interactive: bool,
    raw_reasoning_visibility: RawReasoningVisibility,
    config: Option<Config>,
    output: mpsc::UnboundedSender<BackgroundEvent>,
) -> PickerBackground {
    spawn_app_server_page_loaders(
        vec![AppServerPickerBackend {
            pending_archives: Vec::new(),
            uses_remote_filesystem,
            session: app_server,
            archive_request_handle,
            include_non_interactive,
            raw_reasoning_visibility,
            config,
        }],
        output,
    )
}

fn spawn_app_server_page_loaders(
    backends: Vec<AppServerPickerBackend>,
    output: mpsc::UnboundedSender<BackgroundEvent>,
) -> PickerBackground {
    let mut sources = Vec::with_capacity(backends.len());
    for backend in backends {
        sources.push(spawn_app_server_source(backend));
    }
    sources::spawn(sources, output)
}

fn spawn_app_server_source(backend: AppServerPickerBackend) -> sources::Source {
    let AppServerPickerBackend {
        pending_archives,
        uses_remote_filesystem,
        session: app_server,
        archive_request_handle,
        include_non_interactive,
        raw_reasoning_visibility,
        config,
    } = backend;
    let backend_id = app_server.backend_id();
    let initial_mode = if app_server.uses_remote_workspace() {
        PageLoadMode::StoreDefault
    } else {
        PageLoadMode::StateDbOnly
    };
    let (bg_tx, events) = mpsc::unbounded_channel();
    let (request_tx, mut request_rx) = mpsc::unbounded_channel::<PickerLoadRequest>();

    let task = tokio::spawn(async move {
        // A parked Cloud archive only delays its own source. Other rows are usable meanwhile.
        for outcome in pending_archives {
            tokio::select! {
                biased;
                _ = bg_tx.closed() => return,
                () = outcome => {}
            }
        }
        let mut app_server = app_server;
        let mut page_cwd_filter = PageCwdFilter::default();
        while let Some(request) = request_rx.recv().await {
            match request {
                PickerLoadRequest::Page(request) => {
                    let mode = request.mode;
                    let provider_filter = request.provider_filter;
                    let cwd_filter = page_cwd_filter.for_request(
                        request.cursor.as_ref(),
                        request.cwd_filter.as_deref(),
                        request.filter_mode,
                        uses_remote_filesystem,
                    );
                    let cursor = request.cursor.map(|cursor| match cursor {
                        PageCursor::AppServer(cursor) => cursor,
                        PageCursor::Catalog | PageCursor::SourcesPending => {
                            unreachable!("catalog cursors never reach a source")
                        }
                    });
                    let params = thread_list_params(
                        cursor,
                        cwd_filter,
                        request.status,
                        provider_filter,
                        request.sort_key,
                        include_non_interactive,
                        matches!(request.mode, PageLoadMode::StateDbOnly),
                    );
                    let page = tokio::select! {
                        page = load_app_server_page(&mut app_server, params) => page,
                        _ = bg_tx.closed() => continue,
                    };
                    let _ = bg_tx.send(BackgroundEvent::Page {
                        request_token: request.request_token,
                        search_token: request.search_token,
                        mode,
                        page,
                    });
                }
                PickerLoadRequest::Acknowledge {
                    thread_id,
                    revision,
                    ..
                } => match app_server.acknowledge_read(thread_id, revision).await {
                    Ok(state) => {
                        let _ = bg_tx.send(BackgroundEvent::Acknowledged {
                            backend_id,
                            thread_id,
                            revision: unread_revision(Some(state)),
                        });
                    }
                    Err(error) => {
                        warn!(%thread_id, %error, "Could not acknowledge viewed transcript")
                    }
                },
                PickerLoadRequest::Preview { thread_id, .. } => {
                    let preview = tokio::select! {
                        preview = load_transcript_preview(&mut app_server, thread_id, config.as_ref()) => preview,
                        _ = bg_tx.closed() => continue,
                    };
                    let _ = bg_tx.send(BackgroundEvent::Preview {
                        backend_id,
                        thread_id,
                        preview,
                    });
                }
                PickerLoadRequest::Transcript {
                    thread_id,
                    cancellation,
                    ..
                } => {
                    tokio::select! {
                        transcript = load_session_transcript(
                            &mut app_server,
                            thread_id,
                            raw_reasoning_visibility,
                            config.as_ref(),
                        ) => {
                            let _ = bg_tx.send(BackgroundEvent::Transcript {
                                backend_id, thread_id,
                                transcript: transcript.map(|cells| LoadedTranscript {
                                    cells, unread_revision: app_server.unread_revisions.remove(&thread_id),
                                }),
                            });
                        }
                        _ = cancellation => {}
                        _ = bg_tx.closed() => {}
                    }
                }
                PickerLoadRequest::Archive { thread_id, .. } => {
                    let result = archive_request_handle
                        .request_typed::<ThreadArchiveResponse>(ClientRequest::ThreadArchive {
                            request_id: RequestId::String(format!(
                                "resume-picker-archive-{}",
                                Uuid::new_v4()
                            )),
                            params: ThreadArchiveParams {
                                thread_id: thread_id.to_string(),
                            },
                        })
                        .await
                        .map(|_| ())
                        .map_err(std::io::Error::other);
                    let _ = bg_tx.send(BackgroundEvent::Archive {
                        backend_id,
                        thread_id,
                        result,
                    });
                }
                PickerLoadRequest::Unarchive { thread_id, .. } => {
                    let result = archive_request_handle
                        .request_typed::<ThreadUnarchiveResponse>(ClientRequest::ThreadUnarchive {
                            request_id: RequestId::String(format!(
                                "resume-picker-unarchive-{}",
                                Uuid::new_v4()
                            )),
                            params: ThreadUnarchiveParams {
                                thread_id: thread_id.to_string(),
                            },
                        })
                        .await
                        .map(|response| SessionTarget {
                            backend_id: app_server.backend_id(),
                            path: response.thread.path,
                            thread_id,
                            cwd: Some(response.thread.cwd.to_path_buf()),
                            history_mode: Some(response.thread.history_mode),
                        })
                        .map_err(std::io::Error::other);
                    let _ = bg_tx.send(BackgroundEvent::Unarchive { thread_id, result });
                }
            }
        }
        if let Err(err) = app_server.shutdown().await {
            warn!(%err, "Failed to shut down app-server picker session");
        }
    });

    sources::Source {
        backend_id,
        initial_mode,
        loader: Arc::new(move |request: PickerLoadRequest| {
            let _ = request_tx.send(request);
        }),
        events,
        task,
    }
}

/// Returns the human-readable column header for the given sort key.
fn sort_key_label(sort_key: ThreadSortKey) -> &'static str {
    match sort_key {
        ThreadSortKey::CreatedAt => "Created",
        ThreadSortKey::UpdatedAt | ThreadSortKey::RecencyAt | ThreadSortKey::SectionPosition => {
            "Updated"
        }
    }
}

/// RAII guard that ensures we leave the alt-screen on scope exit.
struct AltScreenGuard<'a> {
    tui: &'a mut Tui,
}

impl<'a> AltScreenGuard<'a> {
    fn enter(tui: &'a mut Tui) -> Self {
        let _ = tui.enter_alt_screen();
        Self { tui }
    }
}

impl Drop for AltScreenGuard<'_> {
    fn drop(&mut self) {
        let _ = self.tui.leave_alt_screen();
    }
}

struct PickerState {
    backend_id: crate::backend_id::BackendId,
    cloud_backends: HashSet<BackendId>,
    clock_format: ClockFormat,
    use_theme_colors: bool,
    copy_on_select: bool,
    copy_on_select_clear_selection: bool,
    mouse_scroll_speed: f64,
    bidi_layout: bool,
    // Resolve local filesystem membership once per cwd for each page-loading cycle.
    local_cwd_matches: HashMap<PathBuf, bool>,
    requester: FrameRequester,
    relative_time_reference: Option<DateTime<Utc>>,
    pagination: PaginationState,
    all_rows: Vec<Row>,
    filtered_rows: Vec<Row>,
    seen_rows: HashSet<SeenRowKey>,
    selected: usize,
    scroll_top: usize,
    pending_page_down_target: Option<usize>,
    frozen_footer_percent: Option<u8>,
    query: String,
    search_state: SearchState,
    listing_token: usize,
    next_request_token: usize,
    next_search_token: usize,
    picker_loader: PickerLoader,
    view_rows: Option<usize>,
    view_width: Option<u16>,
    provider_filter: ProviderFilter,
    filter_mode: SessionFilterMode,
    status: SessionStatus,
    filter_cwd: Option<PathBuf>,
    local_filter_cwd: Option<PathBuf>,
    repo_filter_available: bool,
    toolbar_focus: ToolbarControl,
    density: SessionListDensity,
    launch_context: SessionPickerLaunchContext,
    view_persistence: Option<SessionPickerViewPersistence>,
    action: SessionPickerAction,
    sort_key: ThreadSortKey,
    inline_error: Option<String>,
    directory_load_failed: bool,
    archive_state: archive::ArchiveState,
    expanded_thread_id: Option<(BackendId, ThreadId)>,
    transcript_previews: HashMap<(BackendId, ThreadId), TranscriptPreviewState>,
    transcript_cells: HashMap<(BackendId, ThreadId), SessionTranscriptState>,
    pending_transcript_open: Option<(BackendId, ThreadId)>,
    unread: HashMap<(BackendId, ThreadId), String>,
    overlay_backend_id: BackendId,
    overlay_receipt: Option<PickerLoadRequest>,
    pending_transcript_cancellation: Option<oneshot::Sender<()>>,
    transcript_loading_frame_shown: bool,
    overlay: Option<Overlay>,
    keymap: RuntimeKeymap,
    initial_page_mode: PageLoadMode,
    chord_matcher: crate::keymap::KeyChordMatcher,
}

#[derive(Clone, Copy, Debug)]
enum SearchState {
    Idle,
    Active { token: usize },
}

#[derive(Clone)]
enum TranscriptPreviewState {
    Loading,
    Loaded(Vec<TranscriptPreviewLine>),
    Failed,
}

struct LoadedTranscript {
    cells: TranscriptCells,
    unread_revision: Option<String>,
}

enum SessionTranscriptState {
    Loading,
    Loaded(LoadedTranscript),
    Failed,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct TranscriptPreviewLine {
    speaker: TranscriptPreviewSpeaker,
    text: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TranscriptPreviewSpeaker {
    User,
    Assistant,
}

enum LoadTrigger {
    Scroll,
    Search { token: usize },
}

async fn load_app_server_page(
    app_server: &mut AppServerSession,
    params: ThreadListParams,
) -> std::io::Result<PickerPage> {
    let response = app_server
        .discover_threads(params)
        .await
        .map_err(std::io::Error::other)?;
    let num_scanned_files = response.data.len();
    let (rows, history_modes): (Vec<_>, HashMap<_, _>) = response
        .data
        .into_iter()
        .filter_map(|thread| {
            let history_mode = thread.history_mode;
            let row = row_from_app_server_thread(thread)?;
            let thread_id = row.thread_id?;
            Some((row, (thread_id, history_mode)))
        })
        .unzip();

    Ok(PickerPage {
        rows,
        read_states: response.read_states.unwrap_or_default(),
        history_modes,
        next_cursor: response.next_cursor.map(PageCursor::AppServer),
        num_scanned_files,
        reached_scan_cap: false,
    })
}

impl SearchState {
    fn active_token(&self) -> Option<usize> {
        match self {
            SearchState::Idle => None,
            SearchState::Active { token } => Some(*token),
        }
    }

    fn is_active(&self) -> bool {
        self.active_token().is_some()
    }
}

#[derive(Clone)]
#[cfg_attr(test, derive(Debug, PartialEq))]
struct Row {
    backend_id: Option<crate::backend_id::BackendId>,
    history_mode: Option<ThreadHistoryMode>,
    path: Option<PathBuf>,
    preview: String,
    thread_id: Option<ThreadId>,
    thread_name: Option<String>,
    created_at: Option<DateTime<Utc>>,
    updated_at: Option<DateTime<Utc>>,
    cwd: Option<PathBuf>,
    git_branch: Option<String>,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
enum SeenRowKey {
    Path(PathBuf),
    Thread(ThreadId),
}

impl Row {
    fn seen_key(&self) -> Option<SeenRowKey> {
        if let Some(path) = self.path.clone() {
            return Some(SeenRowKey::Path(path));
        }
        self.thread_id.map(SeenRowKey::Thread)
    }

    fn display_preview(&self) -> &str {
        self.thread_name.as_deref().unwrap_or(&self.preview)
    }

    fn matches_query(&self, query: &str) -> bool {
        if self.preview.to_lowercase().contains(query) {
            return true;
        }
        if let Some(thread_name) = self.thread_name.as_ref()
            && thread_name.to_lowercase().contains(query)
        {
            return true;
        }
        if self
            .thread_id
            .is_some_and(|thread_id| thread_id.to_string().to_lowercase().contains(query))
        {
            return true;
        }
        if self
            .git_branch
            .as_ref()
            .is_some_and(|branch| branch.to_lowercase().contains(query))
        {
            return true;
        }
        if self
            .cwd
            .as_ref()
            .is_some_and(|cwd| cwd.to_string_lossy().to_lowercase().contains(query))
        {
            return true;
        }
        false
    }
}

impl PickerState {
    fn label_style(&self, row: &Row) -> ThreadLabelStyle {
        ThreadLabelStyle::from_is_cloud(
            self.cloud_backends
                .contains(&row.backend_id.unwrap_or(self.backend_id)),
        )
    }

    fn new(
        backend_id: crate::backend_id::BackendId,
        requester: FrameRequester,
        picker_loader: PickerLoader,
        provider_filter: ProviderFilter,
        show_all: bool,
        filter_cwd: Option<PathBuf>,
        action: SessionPickerAction,
    ) -> Self {
        Self {
            backend_id,
            cloud_backends: HashSet::new(),
            clock_format: ClockFormat::system(),
            use_theme_colors: true,
            copy_on_select: false,
            copy_on_select_clear_selection: false,
            mouse_scroll_speed: 1.0,
            bidi_layout: false,
            requester,
            relative_time_reference: None,
            pagination: PaginationState::new(),
            all_rows: Vec::new(),
            filtered_rows: Vec::new(),
            seen_rows: HashSet::new(),
            selected: 0,
            scroll_top: 0,
            pending_page_down_target: None,
            frozen_footer_percent: None,
            query: String::new(),
            search_state: SearchState::Idle,
            listing_token: 0,
            next_request_token: 0,
            next_search_token: 0,
            picker_loader,
            view_rows: None,
            view_width: None,
            provider_filter,
            filter_mode: SessionFilterMode::from_show_all(show_all, filter_cwd.as_deref()),
            status: SessionStatus::Active,
            local_filter_cwd: filter_cwd.clone(),
            local_cwd_matches: HashMap::new(),
            filter_cwd,
            repo_filter_available: false,
            toolbar_focus: ToolbarControl::Filter,
            density: SessionListDensity::Comfortable,
            launch_context: SessionPickerLaunchContext::Startup,
            view_persistence: None,
            action,
            sort_key: ThreadSortKey::UpdatedAt,
            inline_error: None,
            directory_load_failed: false,
            archive_state: archive::ArchiveState::default(),
            expanded_thread_id: None,
            transcript_previews: HashMap::new(),
            transcript_cells: HashMap::new(),
            pending_transcript_open: None,
            unread: HashMap::new(),
            overlay_backend_id: backend_id,
            overlay_receipt: None,
            pending_transcript_cancellation: None,
            transcript_loading_frame_shown: false,
            overlay: None,
            keymap: RuntimeKeymap::defaults(),
            initial_page_mode: PageLoadMode::StoreDefault,
            chord_matcher: crate::keymap::KeyChordMatcher::default(),
        }
    }

    fn route_key_chord(&mut self, key: KeyEvent) -> Option<KeyEvent> {
        use crate::keymap::KeyChordMatch;
        use crate::keymap::KeymapContext;
        use crate::keymap::KeymapContextSet;

        let transcript = self.overlay.as_ref().and_then(Overlay::input_transcript);
        let searching = transcript.is_some_and(TranscriptOverlay::is_search_editing);
        let selecting = !searching && transcript.is_some_and(TranscriptOverlay::is_select_mode);
        let mut contexts = KeymapContextSet::new(if searching {
            KeymapContext::Editor
        } else if self.overlay.is_some() {
            KeymapContext::Pager
        } else {
            KeymapContext::List
        });
        if selecting {
            contexts = contexts.with_transcript_select();
        }
        let (key, base_command_copy) =
            self.keymap
                .resolve_layout_with_copy(key, &self.chord_matcher, || contexts);
        let selection_key = if transcript.is_some() {
            base_command_copy.selection_key(key)
        } else {
            key
        };
        if transcript.is_some_and(|view| view.owns_interaction_key(selection_key)) {
            let markdown_chord = selecting
                && match self
                    .chord_matcher
                    .clone()
                    .advance(key, &self.keymap.chords, contexts)
                {
                    KeyChordMatch::Completed(key) => {
                        self.keymap.pager.mark_markdown.is_pressed(key)
                    }
                    KeyChordMatch::Pending(prefix) => {
                        self.keymap.chords.bindings.iter().any(|binding| {
                            binding.action.action == "mark_markdown"
                                && binding.chord.prefix == prefix
                        })
                    }
                    KeyChordMatch::PassThrough
                    | KeyChordMatch::Cancelled
                    | KeyChordMatch::Ignored => false,
                };
            if !markdown_chord {
                if self.chord_matcher.cancel() {
                    self.requester.schedule_frame();
                }
                return Some(selection_key);
            }
        }
        let was_pending = self.chord_matcher.is_pending();
        let result = self
            .chord_matcher
            .advance(key, &self.keymap.chords, contexts);
        if was_pending && !self.chord_matcher.is_pending() {
            self.requester.schedule_frame();
        }
        match result {
            KeyChordMatch::PassThrough => Some(selection_key),
            KeyChordMatch::Completed(dispatch_event) => Some(dispatch_event),
            KeyChordMatch::Pending(_) | KeyChordMatch::Cancelled => {
                self.requester.schedule_frame();
                None
            }
            KeyChordMatch::Ignored => None,
        }
    }

    fn request_frame(&self) {
        self.requester.schedule_frame();
    }

    fn set_repo_filter_available(&mut self, available: bool) {
        self.repo_filter_available = available;
        self.request_frame();
    }

    fn is_transcript_loading(&self) -> bool {
        self.pending_transcript_open.is_some()
    }

    fn note_transcript_loading_frame_drawn(&mut self) -> bool {
        if self.pending_transcript_open.is_some() {
            self.transcript_loading_frame_shown = true;
            true
        } else {
            false
        }
    }

    fn open_pending_transcript_if_ready(&mut self) {
        if !self.transcript_loading_frame_shown {
            return;
        }
        let Some((backend_id, thread_id)) = self.pending_transcript_open else {
            return;
        };
        let Some(SessionTranscriptState::Loaded(cells)) =
            self.transcript_cells.get(&(backend_id, thread_id))
        else {
            return;
        };
        let mut overlay = Overlay::new_transcript(
            cells.cells.clone(),
            self.keymap.pager.clone(),
            self.copy_on_select,
            self.mouse_scroll_speed,
            self.bidi_layout,
        )
        .with_copy_on_select_clear_selection(self.copy_on_select_clear_selection);
        if let Overlay::Transcript(view) = &mut overlay {
            view.set_keymap_bindings(&self.keymap);
        }
        self.chord_matcher.cancel();
        self.overlay_receipt =
            cells
                .unread_revision
                .clone()
                .map(|revision| PickerLoadRequest::Acknowledge {
                    backend_id,
                    thread_id,
                    revision,
                });
        self.overlay_backend_id = backend_id;
        self.overlay = Some(overlay);
        self.pending_transcript_open = None;
        self.transcript_loading_frame_shown = false;
        self.request_frame();
    }

    fn handle_overlay_event(&mut self, tui: &mut Tui, event: TuiEvent) -> Result<()> {
        let Some(overlay) = &mut self.overlay else {
            return Ok(());
        };
        let draw = matches!(
            event,
            TuiEvent::Draw | TuiEvent::FocusGained | TuiEvent::Resume | TuiEvent::Resize(_)
        );
        let hud = self
            .chord_matcher
            .guide(&self.keymap.chords, &self.requester);
        tui.with_shortcut_hud(hud, |tui| overlay.handle_event(tui, event))?;
        if draw
            && tui.is_terminal_focused()
            && let Some(receipt) = self.overlay_receipt.take()
        {
            (self.picker_loader)(receipt);
        }
        if let Overlay::Transcript(transcript) = overlay
            && let Some(thread_id) = transcript.pending_thread_link.take()
        {
            tui.set_mouse_capture(crate::tui::MouseCapture::Inherit)?;
            self.overlay = None;
            self.open_thread_transcript(self.overlay_backend_id, thread_id);
            return Ok(());
        }
        if overlay.is_done() {
            self.overlay = None;
            self.request_frame();
        }
        Ok(())
    }

    fn update_unread(&mut self, key: (BackendId, ThreadId), revision: Option<String>) {
        if let Some(revision) = revision {
            self.unread.insert(key, revision);
        } else {
            self.unread.remove(&key);
        }
    }

    fn unread_revision(&self, row: &Row) -> Option<&String> {
        self.unread
            .get(&(row.backend_id.unwrap_or(self.backend_id), row.thread_id?))
    }

    fn open_selected_transcript(&mut self) {
        let Some(row) = self.filtered_rows.get(self.selected) else {
            return;
        };
        let Some(thread_id) = row.thread_id else {
            self.inline_error = Some("No transcript available for this session".to_string());
            self.request_frame();
            return;
        };
        self.open_thread_transcript(row.backend_id.unwrap_or(self.backend_id), thread_id);
    }

    fn open_thread_transcript(&mut self, backend_id: BackendId, thread_id: ThreadId) {
        let key = (backend_id, thread_id);
        self.pending_transcript_open = Some(key);
        self.transcript_loading_frame_shown = false;
        self.request_frame();
        match self.transcript_cells.get(&key) {
            Some(SessionTranscriptState::Loaded(transcript))
                if self.unread.get(&key) == transcript.unread_revision.as_ref() => {}
            Some(SessionTranscriptState::Loading) => {}
            _ => {
                self.transcript_cells
                    .insert(key, SessionTranscriptState::Loading);
                let (cancellation_tx, cancellation) = oneshot::channel();
                self.pending_transcript_cancellation = Some(cancellation_tx);
                (self.picker_loader)(PickerLoadRequest::Transcript {
                    backend_id,
                    thread_id,
                    cancellation,
                });
            }
        }
    }

    fn handle_transcript_loading_key(&mut self, key: KeyEvent) -> Option<SessionSelection> {
        match key {
            KeyEvent {
                code: KeyCode::Char('c'),
                modifiers,
                ..
            } if modifiers.contains(KeyModifiers::CONTROL) => Some(SessionSelection::Exit),
            key if self.keymap.list.cancel.is_pressed(key) => {
                if let Some(key) = self.pending_transcript_open.take()
                    && matches!(
                        self.transcript_cells.get(&key),
                        Some(SessionTranscriptState::Loading)
                    )
                {
                    self.transcript_cells.remove(&key);
                }
                if let Some(cancellation) = self.pending_transcript_cancellation.take() {
                    let _ = cancellation.send(());
                }
                self.transcript_loading_frame_shown = false;
                self.request_frame();
                None
            }
            _ => None,
        }
    }

    async fn handle_key(&mut self, key: KeyEvent) -> Result<Option<SessionSelection>> {
        self.inline_error = None;
        if self.is_transcript_loading() {
            return Ok(self.handle_transcript_loading_key(key));
        }
        if !self.keymap.list.page_down.is_pressed(key) {
            self.pending_page_down_target = None;
        }
        // The session picker is always searchable, so plain text belongs to
        // the query first. Modified list bindings still route through the
        // runtime keymap below.
        let allow_plain_char_navigation = !is_plain_text_key_event(key);
        match key {
            KeyEvent {
                code: KeyCode::Char('c'),
                modifiers,
                ..
            } if modifiers.contains(KeyModifiers::CONTROL) => {
                return Ok(Some(SessionSelection::Exit));
            }
            _ if self.keymap.list.cancel.is_pressed(key) => {
                if self.query.is_empty() {
                    return Ok(Some(SessionSelection::StartFresh));
                }
                self.clear_query_preserving_selection();
            }
            KeyEvent {
                code: KeyCode::Char('t'),
                modifiers,
                ..
            } if modifiers.contains(KeyModifiers::CONTROL) => {
                self.open_selected_transcript();
            }
            KeyEvent {
                code: KeyCode::Char('e'),
                modifiers,
                ..
            } if modifiers.contains(KeyModifiers::CONTROL) => {
                self.toggle_selected_expansion();
            }
            KeyEvent {
                code: KeyCode::Char('\u{0014}'),
                modifiers: KeyModifiers::NONE,
                ..
            } /* ^T */ => {
                self.open_selected_transcript();
            }
            KeyEvent {
                code: KeyCode::Char('\u{0005}'),
                modifiers: KeyModifiers::NONE,
                ..
            } /* ^E */ => {
                self.toggle_selected_expansion();
            }
            KeyEvent {
                code: KeyCode::Char('o'),
                modifiers,
                ..
            } if modifiers.contains(KeyModifiers::CONTROL) => {
                self.toggle_density().await;
            }
            KeyEvent {
                code: KeyCode::Char('\u{000f}'),
                modifiers: KeyModifiers::NONE,
                ..
            } /* ^O */ => {
                self.toggle_density().await;
            }
            _ if self.keymap.list.accept.is_pressed(key)
                && !matches!(self.archive_state, archive::ArchiveState::Idle) => {}
            _ if self.keymap.list.accept.is_pressed(key) => {
                if let Some(row) = self.filtered_rows.get(self.selected) {
                    let path = row.path.clone();
                    if let Some(thread_id) = row.thread_id {
                        if self.status == SessionStatus::Archived {
                            self.request_unarchive(thread_id, row.backend_id.unwrap_or(self.backend_id));
                            return Ok(None);
                        }
                        return Ok(Some(self.action.selection(SessionTarget {
                            backend_id: row.backend_id.unwrap_or(self.backend_id),
                            path,
                            thread_id,
                            cwd: row.cwd.clone(),
                            history_mode: row.history_mode,
                        })));
                    }
                    self.inline_error = Some(match path {
                        Some(path) => {
                            format!("Failed to read session metadata from {}", path.display())
                        }
                        None => {
                            String::from("Failed to read session metadata from selected session")
                        }
                    });
                    self.request_frame();
                }
            }
            _ if allow_plain_char_navigation && self.keymap.list.move_up.is_pressed(key) => {
                if self.selected > 0 {
                    self.selected -= 1;
                    self.ensure_selected_visible();
                }
                self.request_frame();
            }
            _ if allow_plain_char_navigation && self.keymap.list.move_down.is_pressed(key) => {
                if self.selected + 1 < self.filtered_rows.len() {
                    self.selected += 1;
                    self.ensure_selected_visible();
                }
                self.maybe_load_more_for_scroll();
                self.request_frame();
            }
            _ if allow_plain_char_navigation && self.keymap.list.page_up.is_pressed(key) => {
                let step = self.view_rows.unwrap_or(10).max(1);
                if self.selected > 0 {
                    self.selected = self.selected.saturating_sub(step);
                    self.ensure_selected_visible();
                    self.request_frame();
                }
            }
            _ if allow_plain_char_navigation && self.keymap.list.jump_top.is_pressed(key)
                && !self.filtered_rows.is_empty() => {
                    self.selected = 0;
                    self.ensure_selected_visible();
                    self.request_frame();
                }
            _ if allow_plain_char_navigation && self.keymap.list.jump_bottom.is_pressed(key)
                && !self.filtered_rows.is_empty() => {
                    self.selected = self.filtered_rows.len().saturating_sub(1);
                    self.ensure_selected_visible();
                    self.maybe_load_more_for_scroll();
                    self.request_frame();
                }
            _ if allow_plain_char_navigation && self.keymap.list.page_down.is_pressed(key)
                && !self.filtered_rows.is_empty() => {
                    let step = self.view_rows.unwrap_or(10).max(1);
                    let target = self.selected.saturating_add(step);
                    let max_index = self.filtered_rows.len().saturating_sub(1);
                    if target > max_index && self.pagination.next_cursor.is_some() {
                        self.pending_page_down_target = Some(target);
                        self.load_more_if_needed(LoadTrigger::Scroll);
                    } else {
                        self.selected = target.min(max_index);
                        self.ensure_selected_visible();
                        self.maybe_load_more_for_scroll();
                    }
                    self.request_frame();
                }
            KeyEvent {
                code: KeyCode::Tab, ..
            } => {
                self.focus_next_toolbar_control();
                self.request_frame();
            }
            KeyEvent {
                code: KeyCode::BackTab,
                ..
            } => {
                self.focus_previous_toolbar_control();
                self.request_frame();
            }
            _ if allow_plain_char_navigation && self.keymap.list.move_left.is_pressed(key) => {
                self.change_focused_toolbar_value(ToolbarValueDirection::Previous);
                self.request_frame();
            }
            _ if allow_plain_char_navigation && self.keymap.list.move_right.is_pressed(key) => {
                self.change_focused_toolbar_value(ToolbarValueDirection::Next);
                self.request_frame();
            }
            KeyEvent {
                code: KeyCode::Backspace,
                ..
            } => {
                let mut new_query = self.query.clone();
                new_query.pop();
                self.set_query(new_query);
            }
            _ if self.archive_shortcut_available()
                && crate::key_hint::ctrl(KeyCode::Char('a')).is_press(key) =>
            {
                self.request_archive_for_selected_session();
            }
            KeyEvent {
                code: KeyCode::Char(c),
                modifiers,
                ..
            }
                // basic text input for search
                if !modifiers.contains(KeyModifiers::CONTROL)
                    && !modifiers.contains(KeyModifiers::ALT)
                => {
                    let mut new_query = self.query.clone();
                    new_query.push(c);
                    self.set_query(new_query);
                }
            _ => {}
        }
        Ok(None)
    }

    fn handle_paste(&mut self, pasted: String) {
        if self.is_transcript_loading() {
            return;
        }
        let Some(pasted) = normalize_pasted_search_query(&pasted) else {
            return;
        };
        let mut new_query = self.query.clone();
        if !new_query.is_empty() && !new_query.ends_with(char::is_whitespace) {
            new_query.push(' ');
        }
        new_query.push_str(&pasted);
        self.set_query(new_query);
    }

    fn start_initial_load(&mut self) {
        self.directory_load_failed = false;
        self.relative_time_reference = Some(Utc::now());
        self.reset_pagination();
        self.unread.clear();
        self.all_rows.clear();
        self.filtered_rows.clear();
        self.seen_rows.clear();
        self.local_cwd_matches.clear();
        self.selected = 0;
        self.pending_page_down_target = None;
        self.frozen_footer_percent = None;

        let search_token = if self.query.is_empty() {
            self.search_state = SearchState::Idle;
            None
        } else {
            let token = self.allocate_search_token();
            self.search_state = SearchState::Active { token };
            Some(token)
        };

        let request_token = self.allocate_request_token();
        self.listing_token = request_token;
        let mode = self.initial_page_mode;
        self.pagination
            .start_load(request_token, search_token, mode);
        self.request_frame();

        (self.picker_loader)(PickerLoadRequest::Page(PageLoadRequest {
            filter_owner: self.backend_id,
            cursor: None,
            request_token,
            listing_token: self.listing_token,
            search_token,
            mode,
            filter_mode: self.filter_mode,
            cwd_filter: self.active_cwd_filter(),
            status: self.status,
            provider_filter: self.provider_filter.clone(),
            sort_key: self.sort_key,
        }));
    }

    async fn handle_background_event(
        &mut self,
        event: BackgroundEvent,
    ) -> Result<Option<SessionSelection>> {
        match event {
            BackgroundEvent::PartialPage {
                listing_token,
                page,
            } => {
                if listing_token != self.listing_token {
                    return Ok(None);
                }
                self.ingest_page(page);
                self.continue_search_if_needed();
            }
            BackgroundEvent::SourceError {
                listing_token,
                next_cursor,
            } => {
                if listing_token != self.listing_token {
                    return Ok(None);
                }
                self.pagination.next_cursor = next_cursor;
                self.continue_search_if_needed();
                if self.filter_mode != SessionFilterMode::All {
                    self.directory_load_failed = true;
                } else {
                    self.inline_error =
                        Some("Could not load one backend. Reopen the picker to retry.".into());
                }
                self.request_frame();
            }
            BackgroundEvent::Page {
                request_token,
                search_token,
                mode,
                page,
            } => {
                let Some(pending) = self.pagination.finish_load(request_token) else {
                    return Ok(None);
                };
                self.pagination.next_page_mode = mode;
                let page_has_rows = matches!(&page, Ok(page) if !page.rows.is_empty());
                // Fall back only when the initial DB listing is unusable. Once SQLite returns
                // rows, its pagination is authoritative and an empty later page ends the list.
                let should_restart_from_store =
                    mode == PageLoadMode::StateDbOnly && self.all_rows.is_empty() && !page_has_rows;
                if should_restart_from_store {
                    let request_token = self.allocate_request_token();
                    let search_token = pending.search_token.or(search_token);
                    self.pagination.reset();
                    self.pagination.start_load(
                        request_token,
                        search_token,
                        PageLoadMode::StoreDefault,
                    );
                    (self.picker_loader)(PickerLoadRequest::Page(PageLoadRequest {
                        filter_owner: self.backend_id,
                        cursor: None,
                        request_token,
                        listing_token: self.listing_token,
                        search_token,
                        mode: PageLoadMode::StoreDefault,
                        filter_mode: self.filter_mode,
                        cwd_filter: self.active_cwd_filter(),
                        status: self.status,
                        provider_filter: self.provider_filter.clone(),
                        sort_key: self.sort_key,
                    }));
                    return Ok(None);
                }
                let page = match page {
                    Ok(page) => page,
                    Err(_) if !self.all_rows.is_empty() => {
                        self.pagination.next_cursor = None;
                        self.pending_page_down_target = None;
                        self.frozen_footer_percent = None;
                        self.search_state = SearchState::Idle;
                        self.inline_error = Some("Could not load more sessions".to_string());
                        self.request_frame();
                        return Ok(None);
                    }
                    Err(err) => return Err(err.into()),
                };
                self.ingest_page(page);
                self.complete_pending_page_down();
                let completed_token = self.search_state.active_token();
                self.continue_search_if_token_matches(completed_token);
            }
            BackgroundEvent::Preview {
                backend_id,
                thread_id,
                preview,
            } => {
                // Archiving removes the owned cache entry; ignore its late preview.
                if !matches!(
                    self.transcript_previews.get(&(backend_id, thread_id)),
                    Some(TranscriptPreviewState::Loading)
                ) {
                    return Ok(None);
                }
                self.transcript_previews.insert(
                    (backend_id, thread_id),
                    match preview {
                        Ok(lines) => TranscriptPreviewState::Loaded(lines),
                        Err(_) => TranscriptPreviewState::Failed,
                    },
                );
                self.request_frame();
            }
            BackgroundEvent::Acknowledged {
                backend_id,
                thread_id,
                revision,
            } => {
                self.update_unread((backend_id, thread_id), revision);
                self.request_frame();
            }
            BackgroundEvent::Transcript {
                backend_id,
                thread_id,
                transcript,
            } => {
                let key = (backend_id, thread_id);
                if self.pending_transcript_open != Some(key)
                    || !matches!(
                        self.transcript_cells.get(&key),
                        Some(SessionTranscriptState::Loading)
                    )
                {
                    return Ok(None);
                }
                self.pending_transcript_cancellation = None;
                match transcript {
                    Ok(cells) => {
                        self.update_unread(key, cells.unread_revision.clone());
                        self.transcript_cells
                            .insert(key, SessionTranscriptState::Loaded(cells));
                        self.open_pending_transcript_if_ready();
                    }
                    Err(_) => {
                        self.transcript_cells
                            .insert(key, SessionTranscriptState::Failed);
                        self.chord_matcher.cancel();
                        self.pending_transcript_open = None;
                        self.transcript_loading_frame_shown = false;
                        self.inline_error = Some("Could not load transcript preview".to_string());
                    }
                }
                self.request_frame();
            }
            BackgroundEvent::Archive {
                backend_id,
                thread_id,
                result,
            } => {
                self.handle_archive_result(backend_id, thread_id, result);
            }
            BackgroundEvent::Unarchive { thread_id, result } => {
                return Ok(self.handle_unarchive_result(thread_id, result));
            }
        }
        Ok(None)
    }

    fn reset_pagination(&mut self) {
        self.pagination.reset();
        self.frozen_footer_percent = None;
    }

    fn ingest_page(&mut self, page: PickerPage) {
        let selected_key = self
            .filtered_rows
            .get(self.selected)
            .and_then(Row::seen_key);
        let pending_page_down_distance = self
            .pending_page_down_target
            .map(|target| target.saturating_sub(self.selected));
        let PickerPage {
            rows,
            mut read_states,
            history_modes,
            next_cursor,
            num_scanned_files,
            reached_scan_cap,
        } = page;
        self.pagination
            .complete_page(next_cursor, num_scanned_files, reached_scan_cap);
        for mut row in rows {
            if let Some(thread_id) = row.thread_id {
                row.history_mode = history_modes.get(&thread_id).copied();
                self.update_unread(
                    (row.backend_id.unwrap_or(self.backend_id), thread_id),
                    unread_revision(read_states.remove(&thread_id.to_string())),
                );
            }
            if self.filter_mode != SessionFilterMode::All
                && let Some(cwd) = row.cwd.as_ref()
                && !self.local_cwd_matches.contains_key(cwd)
            {
                let matches = self.row_matches_local_cwd(&row);
                self.local_cwd_matches.insert(cwd.clone(), matches);
            }
            if let Some(seen_key) = row.seen_key() {
                if self.seen_rows.insert(seen_key.clone()) {
                    self.all_rows.push(row);
                } else if let Some(existing) = self.all_rows.iter_mut().find(|existing| {
                    existing.seen_key().as_ref() == Some(&seen_key)
                        && existing.backend_id == row.backend_id
                        && existing.thread_id == row.thread_id
                }) {
                    // Preserve the pre-catalog behavior where metadata from a later page wins.
                    existing.history_mode = row.history_mode;
                }
            } else {
                self.all_rows.push(row);
            }
        }

        let sort_key = self.sort_key;
        self.all_rows.sort_by_key(|row| {
            std::cmp::Reverse(match sort_key {
                ThreadSortKey::CreatedAt => row.created_at,
                ThreadSortKey::UpdatedAt
                | ThreadSortKey::RecencyAt
                | ThreadSortKey::SectionPosition => row.updated_at.or(row.created_at),
            })
        });
        self.apply_filter();
        if let Some(selected_key) = selected_key
            && let Some(index) = self
                .filtered_rows
                .iter()
                .position(|row| row.seen_key().as_ref() == Some(&selected_key))
        {
            self.selected = index;
            if let Some(distance) = pending_page_down_distance {
                self.pending_page_down_target = Some(index.saturating_add(distance));
            }
            self.ensure_selected_visible();
            self.request_frame();
        }
    }

    fn complete_pending_page_down(&mut self) {
        let Some(target) = self.pending_page_down_target else {
            return;
        };
        if self.filtered_rows.is_empty() {
            return;
        }

        let max_index = self.filtered_rows.len().saturating_sub(1);
        if target > max_index && self.pagination.next_cursor.is_some() {
            self.load_more_if_needed(LoadTrigger::Scroll);
            return;
        }

        self.pending_page_down_target = None;
        self.selected = target.min(max_index);
        self.ensure_selected_visible();
        self.maybe_load_more_for_scroll();
        self.request_frame();
    }

    fn apply_filter(&mut self) {
        self.chord_matcher.cancel();
        let base_iter = self
            .all_rows
            .iter()
            .filter(|row| self.row_matches_filter(row));
        if self.query.is_empty() {
            self.filtered_rows = base_iter.cloned().collect();
        } else {
            let q = self.query.to_lowercase();
            self.filtered_rows = base_iter.filter(|r| r.matches_query(&q)).cloned().collect();
        }
        if self.selected >= self.filtered_rows.len() {
            self.selected = self.filtered_rows.len().saturating_sub(1);
        }
        if self.filtered_rows.is_empty() {
            self.scroll_top = 0;
        }
        self.ensure_selected_visible();
        self.request_frame();
    }

    fn row_matches_filter(&self, row: &Row) -> bool {
        self.filter_mode == SessionFilterMode::All
            || self.local_filter_cwd.is_none()
            || row
                .cwd
                .as_ref()
                .and_then(|cwd| self.local_cwd_matches.get(cwd))
                .copied()
                .unwrap_or(false)
    }

    fn row_matches_local_cwd(&self, row: &Row) -> bool {
        let Some(filter_cwd) = self.local_filter_cwd.as_ref() else {
            return true;
        };
        let Some(row_cwd) = row.cwd.as_ref() else {
            return false;
        };
        paths_match(row_cwd, filter_cwd)
            || (self.filter_mode == SessionFilterMode::Repo
                && codex_git_utils::repository_identity(row_cwd)
                    .zip(codex_git_utils::repository_identity(filter_cwd))
                    .is_some_and(|(row, filter)| {
                        row.common_dir == filter.common_dir
                            && row.relative_cwd == filter.relative_cwd
                    }))
    }

    fn set_query(&mut self, new_query: String) {
        if self.query == new_query {
            return;
        }
        self.query = new_query;
        self.selected = 0;
        self.apply_filter();
        if self.query.is_empty() {
            self.search_state = SearchState::Idle;
            return;
        }
        if !self.filtered_rows.is_empty() {
            self.search_state = SearchState::Idle;
            return;
        }
        if self.pagination.reached_scan_cap || self.pagination.next_cursor.is_none() {
            self.search_state = SearchState::Idle;
            return;
        }
        let token = self.allocate_search_token();
        self.search_state = SearchState::Active { token };
        self.load_more_if_needed(LoadTrigger::Search { token });
    }

    fn clear_query_preserving_selection(&mut self) {
        let selected_key = self
            .filtered_rows
            .get(self.selected)
            .and_then(Row::seen_key);
        self.query.clear();
        self.search_state = SearchState::Idle;
        self.apply_filter();
        if let Some(selected_key) = selected_key
            && let Some(index) = self
                .filtered_rows
                .iter()
                .position(|row| row.seen_key().as_ref() == Some(&selected_key))
        {
            self.selected = index;
            self.ensure_selected_visible();
            self.request_frame();
        }
    }

    fn continue_search_if_needed(&mut self) {
        let Some(token) = self.search_state.active_token() else {
            return;
        };
        if !self.filtered_rows.is_empty() {
            self.search_state = SearchState::Idle;
            return;
        }
        if self.pagination.reached_scan_cap || self.pagination.next_cursor.is_none() {
            self.search_state = SearchState::Idle;
            return;
        }
        self.load_more_if_needed(LoadTrigger::Search { token });
    }

    fn continue_search_if_token_matches(&mut self, completed_token: Option<usize>) {
        let Some(active) = self.search_state.active_token() else {
            return;
        };
        if let Some(token) = completed_token
            && token != active
        {
            return;
        }
        self.continue_search_if_needed();
    }

    fn ensure_selected_visible(&mut self) {
        if self.filtered_rows.is_empty() {
            self.scroll_top = 0;
            return;
        }
        let viewport_rows = self.view_rows.unwrap_or(usize::MAX).max(1);
        if self.selected < self.scroll_top {
            self.scroll_top = self.selected;
        }
        while self.rendered_height_between(self.scroll_top, self.selected)
            > self.available_content_rows(viewport_rows)
            && self.scroll_top < self.selected
        {
            self.scroll_top += 1;
        }
    }

    fn ensure_minimum_rows_for_view(&mut self, minimum_rows: usize) {
        if minimum_rows == 0 {
            return;
        }
        if self.pagination.is_loading() || self.pagination.next_cursor.is_none() {
            return;
        }
        let rendered_rows = if self.filtered_rows.is_empty() {
            0
        } else {
            self.rendered_height_between(/*start*/ 0, self.filtered_rows.len() - 1)
        };
        if rendered_rows >= self.available_content_rows(minimum_rows) {
            return;
        }
        if let Some(token) = self.search_state.active_token() {
            self.load_more_if_needed(LoadTrigger::Search { token });
        } else {
            self.load_more_if_needed(LoadTrigger::Scroll);
        }
    }

    fn update_viewport(&mut self, rows: usize, width: u16) {
        self.view_rows = if rows == 0 { None } else { Some(rows) };
        self.view_width = Some(width);
        self.ensure_selected_visible();
    }

    fn maybe_load_more_for_scroll(&mut self) {
        if self.pagination.is_loading() || self.pagination.next_cursor.is_none() {
            return;
        }
        if self.filtered_rows.is_empty() {
            return;
        }
        let remaining = self.filtered_rows.len().saturating_sub(self.selected + 1);
        if remaining <= LOAD_NEAR_THRESHOLD {
            self.load_more_if_needed(LoadTrigger::Scroll);
        }
    }

    fn load_more_if_needed(&mut self, trigger: LoadTrigger) {
        let Some((cursor, mode)) = self.pagination.next_page() else {
            return;
        };
        self.freeze_footer_percent();
        let request_token = self.allocate_request_token();
        let search_token = match trigger {
            LoadTrigger::Scroll => None,
            LoadTrigger::Search { token } => Some(token),
        };
        self.pagination
            .start_load(request_token, search_token, mode);
        self.request_frame();

        (self.picker_loader)(PickerLoadRequest::Page(PageLoadRequest {
            filter_owner: self.backend_id,
            cursor: Some(cursor),
            request_token,
            listing_token: self.listing_token,
            search_token,
            mode,
            filter_mode: self.filter_mode,
            cwd_filter: self.active_cwd_filter(),
            status: self.status,
            provider_filter: self.provider_filter.clone(),
            sort_key: self.sort_key,
        }));
    }

    fn freeze_footer_percent(&mut self) {
        let list_height = self.view_rows.unwrap_or_default().min(u16::MAX as usize) as u16;
        self.frozen_footer_percent = Some(picker_footer_scroll_percent(self, list_height));
    }

    fn allocate_request_token(&mut self) -> usize {
        let token = self.next_request_token;
        self.next_request_token = self.next_request_token.wrapping_add(1);
        token
    }

    fn allocate_search_token(&mut self) -> usize {
        let token = self.next_search_token;
        self.next_search_token = self.next_search_token.wrapping_add(1);
        token
    }

    /// Cycles the sort order between creation time and last-updated time.
    ///
    /// Triggers a full reload because the backend must re-sort all sessions.
    /// The existing `all_rows` are cleared and pagination restarts from the
    /// beginning with the new sort key.
    fn toggle_sort_key(&mut self) {
        self.sort_key = match self.sort_key {
            ThreadSortKey::CreatedAt => ThreadSortKey::UpdatedAt,
            ThreadSortKey::UpdatedAt
            | ThreadSortKey::RecencyAt
            | ThreadSortKey::SectionPosition => ThreadSortKey::CreatedAt,
        };
        self.start_initial_load();
    }

    fn change_filter_mode(&mut self, direction: ToolbarValueDirection) {
        let next_filter_mode = self.filter_mode.change(
            direction,
            self.filter_cwd.as_deref(),
            self.repo_filter_available,
        );
        if self.filter_mode == next_filter_mode {
            return;
        }
        self.filter_mode = next_filter_mode;
        self.start_initial_load();
    }

    fn toggle_status(&mut self) {
        self.status = match self.status {
            SessionStatus::Active => SessionStatus::Archived,
            SessionStatus::Archived => SessionStatus::Active,
        };
        self.start_initial_load();
    }

    fn active_cwd_filter(&self) -> Option<PathBuf> {
        match self.filter_mode {
            SessionFilterMode::Cwd | SessionFilterMode::Repo => self.filter_cwd.clone(),
            SessionFilterMode::All => None,
        }
    }

    fn focus_previous_toolbar_control(&mut self) {
        self.toolbar_focus = self.toolbar_focus.previous(self.action);
    }

    fn focus_next_toolbar_control(&mut self) {
        self.toolbar_focus = self.toolbar_focus.next(self.action);
    }

    fn change_focused_toolbar_value(&mut self, direction: ToolbarValueDirection) {
        match self.toolbar_focus {
            ToolbarControl::Sort => self.toggle_sort_key(),
            ToolbarControl::Filter => self.change_filter_mode(direction),
            ToolbarControl::Status => self.toggle_status(),
        }
    }

    async fn toggle_density(&mut self) {
        self.density = self.density.toggle();
        self.ensure_selected_visible();
        if let Err(err) = self.persist_density().await {
            warn!(error = %err, "failed to persist session picker view mode");
            self.inline_error = Some(format!("Failed to save view mode: {err}"));
        }
        self.request_frame();
    }

    async fn persist_density(&self) -> Result<()> {
        let Some(persistence) = &self.view_persistence else {
            return Ok(());
        };

        ConfigEditsBuilder::new(&persistence.codex_home)
            .set_session_picker_view(SessionPickerViewMode::from(self.density))
            .apply()
            .await
            .map_err(|err| color_eyre::eyre::eyre!("failed to write config.toml: {err}"))?;

        Ok(())
    }

    fn toggle_selected_expansion(&mut self) {
        let Some(row) = self.filtered_rows.get(self.selected) else {
            return;
        };
        let Some(thread_id) = row.thread_id else {
            return;
        };
        let backend_id = row.backend_id.unwrap_or(self.backend_id);
        if self.expanded_thread_id == Some((backend_id, thread_id)) {
            self.expanded_thread_id = None;
            self.request_frame();
            return;
        }
        self.expanded_thread_id = Some((backend_id, thread_id));
        if let std::collections::hash_map::Entry::Vacant(e) =
            self.transcript_previews.entry((backend_id, thread_id))
        {
            e.insert(TranscriptPreviewState::Loading);
            (self.picker_loader)(PickerLoadRequest::Preview {
                backend_id,
                thread_id,
            });
        }
        self.request_frame();
    }

    fn rendered_height_between(&self, start: usize, end_inclusive: usize) -> usize {
        self.filtered_rows
            .get(start..=end_inclusive)
            .unwrap_or_default()
            .iter()
            .enumerate()
            .map(|(offset, row)| {
                let row_idx = start + offset;
                let is_selected = row_idx == self.selected;
                let is_expanded = is_selected
                    && row.thread_id.is_some()
                    && self.expanded_thread_id
                        == row
                            .thread_id
                            .map(|id| (row.backend_id.unwrap_or(self.backend_id), id));
                render_session_lines(
                    row,
                    self,
                    is_selected,
                    is_expanded,
                    /*is_zebra*/ false,
                    self.view_width.unwrap_or(u16::MAX),
                )
                .len()
            })
            .sum::<usize>()
            + self.row_separator_height() * end_inclusive.saturating_sub(start)
    }

    fn has_more_above(&self) -> bool {
        self.scroll_top > 0
    }

    fn has_more_below(&self, viewport_height: usize) -> bool {
        if self.filtered_rows.is_empty() {
            return false;
        }
        if self.pagination.next_cursor.is_some() {
            return true;
        }
        let capacity = self.available_content_rows(viewport_height);
        let mut used = 0usize;
        for (offset, row) in self.filtered_rows[self.scroll_top..].iter().enumerate() {
            let row_idx = self.scroll_top + offset;
            let is_selected = row_idx == self.selected;
            let is_expanded = is_selected
                && row.thread_id.is_some()
                && self.expanded_thread_id
                    == row
                        .thread_id
                        .map(|id| (row.backend_id.unwrap_or(self.backend_id), id));
            let row_height = render_session_lines(
                row,
                self,
                is_selected,
                is_expanded,
                /*is_zebra*/ false,
                self.view_width.unwrap_or(u16::MAX),
            )
            .len();
            let separator_height = usize::from(offset > 0) * self.row_separator_height();
            if used + separator_height + row_height > capacity {
                return true;
            }
            used += separator_height + row_height;
        }
        false
    }

    fn available_content_rows(&self, viewport_height: usize) -> usize {
        viewport_height
            .saturating_sub(usize::from(self.has_more_above()))
            .saturating_sub(usize::from(
                self.pagination.next_cursor.is_some()
                    || self.selected + 1 < self.filtered_rows.len(),
            ))
            .max(1)
    }

    fn row_separator_height(&self) -> usize {
        match self.density {
            SessionListDensity::Comfortable => 1,
            SessionListDensity::Dense => 0,
        }
    }
}

fn row_from_app_server_thread(thread: Thread) -> Option<Row> {
    let thread_id = match ThreadId::from_string(&thread.id) {
        Ok(thread_id) => thread_id,
        Err(err) => {
            warn!(thread_id = thread.id, %err, "Skipping app-server picker row with invalid id");
            return None;
        }
    };
    let preview = thread.preview.trim();
    Some(Row {
        backend_id: None,
        history_mode: None,
        path: thread.path,
        preview: if preview.is_empty() {
            String::from("(no message yet)")
        } else {
            preview.to_string()
        },
        thread_id: Some(thread_id),
        thread_name: thread.name,
        created_at: chrono::DateTime::from_timestamp(thread.created_at, 0)
            .map(|dt| dt.with_timezone(&Utc)),
        updated_at: chrono::DateTime::from_timestamp(thread.updated_at, 0)
            .map(|dt| dt.with_timezone(&Utc)),
        cwd: Some(thread.cwd.to_path_buf()),
        git_branch: thread.git_info.and_then(|git_info| git_info.branch),
    })
}

fn thread_list_params(
    cursor: Option<String>,
    cwd_filter: Option<ThreadListCwdFilter>,
    status: SessionStatus,
    provider_filter: ProviderFilter,
    sort_key: ThreadSortKey,
    include_non_interactive: bool,
    use_state_db_only: bool,
) -> ThreadListParams {
    ThreadListParams {
        include_attached_threads: false,
        current_account_only: true,
        included_thread_ids: None,
        excluded_thread_ids: None,
        attached_to_thread_id: None,
        originators: None,
        cursor,
        limit: Some(PAGE_SIZE as u32),
        sort_key: Some(sort_key),
        sort_direction: None,
        model_providers: match provider_filter {
            ProviderFilter::Any => None,
            ProviderFilter::All => Some(Vec::new()),
            ProviderFilter::MatchDefault(default_provider) => Some(vec![default_provider]),
        },
        source_kinds: Some(crate::resume_source_kinds(include_non_interactive)),
        archived: Some(status == SessionStatus::Archived),
        section_id: None,
        project_id: None,
        parent_thread_id: None,
        ancestor_thread_id: None,
        cwd: cwd_filter,
        use_state_db_only,
        search_term: None,
    }
}

pub(crate) fn repository_cwd_filter(
    cwd: &Path,
    uses_remote_filesystem: bool,
) -> ThreadListCwdFilter {
    if !uses_remote_filesystem
        && let Some(cwds) = codex_git_utils::linked_worktree_cwds(cwd)
        && cwds.len() > 1
    {
        return ThreadListCwdFilter::Many(
            cwds.into_iter()
                .map(|cwd| cwd.to_string_lossy().into_owned())
                .collect(),
        );
    }
    ThreadListCwdFilter::One(cwd.to_string_lossy().into_owned())
}

fn local_repo_filter_available(cwd: &Path) -> bool {
    codex_git_utils::linked_worktree_cwds(cwd).is_some_and(|cwds| {
        cwds.into_iter()
            .filter_map(|cwd| dunce::canonicalize(cwd).ok())
            .collect::<HashSet<_>>()
            .len()
            > 1
    })
}

fn paths_match(a: &Path, b: &Path) -> bool {
    path_utils::paths_match_after_normalization(a, b)
}

#[cfg_attr(not(test), allow(dead_code))]
fn parse_timestamp_str(ts: &str) -> Option<DateTime<Utc>> {
    chrono::DateTime::parse_from_rfc3339(ts)
        .map(|dt| dt.with_timezone(&Utc))
        .ok()
}

fn draw_picker(tui: &mut Tui, state: &PickerState, screen_size: Size) -> std::io::Result<()> {
    let hud = state
        .chord_matcher
        .guide(&state.keymap.chords, &state.requester);
    tui.draw_with_shortcut_hud(screen_size.height, hud, |frame| {
        layout::render(frame, state)
    })
}

fn list_viewport_width(width: u16) -> u16 {
    width.saturating_sub(PICKER_LIST_HORIZONTAL_INSET)
}

fn search_line(state: &PickerState, width: u16) -> Line<'_> {
    if let Some(error) = state.inline_error.as_deref() {
        return Line::from(truncate_text(error, usize::from(width)).red());
    }
    if state.query.is_empty() {
        "Type to search".set_style(secondary_text_style()).into()
    } else {
        truncate_text(&format!("Search: {}", state.query), usize::from(width)).into()
    }
}

fn toolbar_for_width(state: &PickerState, width: u16) -> Line<'static> {
    let toolbar = toolbar_line(state, /*compact*/ false);
    if toolbar.width() <= usize::from(width) {
        return toolbar;
    }
    let toolbar = toolbar_line(state, /*compact*/ true);
    if toolbar.width() <= usize::from(width) {
        return toolbar;
    }
    // Keep the control affected by the arrow keys visible when the compact strip cannot fit.
    let spans = match state.toolbar_focus {
        ToolbarControl::Filter => filter_control_spans(state, /*compact*/ true),
        ToolbarControl::Sort => sort_control_spans(state, /*compact*/ true),
        ToolbarControl::Status => vec![
            "Status:".set_style(secondary_text_style()),
            toolbar_value(
                match state.status {
                    SessionStatus::Active => "Active",
                    SessionStatus::Archived => "Archived",
                },
                /*active*/ true,
                /*focused*/ true,
            ),
        ],
    };
    spans.into()
}

fn toolbar_line(state: &PickerState, compact: bool) -> Line<'static> {
    let mut spans = Vec::new();
    let separator = if compact && matches!(state.action, SessionPickerAction::Resume) {
        " "
    } else {
        "   "
    };
    spans.extend(filter_control_spans(state, compact));
    spans.push(separator.set_style(secondary_text_style()));
    if matches!(state.action, SessionPickerAction::Resume) {
        let status_focused = state.toolbar_focus == ToolbarControl::Status;
        if compact {
            let active_status = match state.status {
                SessionStatus::Active => "Active",
                SessionStatus::Archived => "Archived",
            };
            spans.push(toolbar_value(
                active_status,
                /*active*/ true,
                status_focused,
            ));
        } else {
            spans.push("Status: ".set_style(secondary_text_style()));
            spans.push(toolbar_value(
                "Active",
                state.status == SessionStatus::Active,
                status_focused,
            ));
            spans.push(toolbar_value(
                "Archived",
                state.status == SessionStatus::Archived,
                status_focused,
            ));
        }
        spans.push(separator.set_style(secondary_text_style()));
    }
    spans.extend(sort_control_spans(state, compact));
    spans.into()
}

fn sort_control_spans(state: &PickerState, compact: bool) -> Vec<Span<'static>> {
    let sort_focused = state.toolbar_focus == ToolbarControl::Sort;
    if compact {
        return vec![
            "Sort:".set_style(secondary_text_style()),
            toolbar_value(
                sort_key_label(state.sort_key),
                /*active*/ true,
                sort_focused,
            ),
        ];
    }
    vec![
        "Sort: ".set_style(secondary_text_style()),
        toolbar_value(
            sort_key_label(ThreadSortKey::UpdatedAt),
            state.sort_key == ThreadSortKey::UpdatedAt,
            sort_focused,
        ),
        toolbar_value(
            sort_key_label(ThreadSortKey::CreatedAt),
            state.sort_key == ThreadSortKey::CreatedAt,
            sort_focused,
        ),
    ]
}

fn filter_control_spans(state: &PickerState, compact: bool) -> Vec<Span<'static>> {
    let filter_focused = state.toolbar_focus == ToolbarControl::Filter;
    if compact || state.filter_cwd.is_none() {
        return vec![
            "Filter:".set_style(secondary_text_style()),
            toolbar_value(
                filter_mode_label(state.filter_mode),
                /*active*/ true,
                filter_focused,
            ),
        ];
    }
    let mut values = vec![
        "Filter: ".set_style(secondary_text_style()),
        toolbar_value(
            filter_mode_label(SessionFilterMode::Cwd),
            state.filter_mode == SessionFilterMode::Cwd,
            filter_focused,
        ),
    ];
    if state.repo_filter_available {
        values.push(toolbar_value(
            filter_mode_label(SessionFilterMode::Repo),
            state.filter_mode == SessionFilterMode::Repo,
            filter_focused,
        ));
    }
    values.push(toolbar_value(
        filter_mode_label(SessionFilterMode::All),
        state.filter_mode == SessionFilterMode::All,
        filter_focused,
    ));
    values
}

fn toolbar_value(label: &'static str, active: bool, focused: bool) -> Span<'static> {
    let value = format!(" {label} ");
    if active {
        value.set_style(if focused {
            crate::bottom_pane::active_tab_style()
        } else {
            let style = crate::style::user_message_style().bold().not_dim();
            style.fg(readable_color_on(Color::Reset, style.bg))
        })
    } else {
        value.set_style(secondary_text_style())
    }
}

fn filter_mode_label(filter_mode: SessionFilterMode) -> &'static str {
    match filter_mode {
        SessionFilterMode::Cwd => "Cwd",
        SessionFilterMode::Repo => "Repo",
        SessionFilterMode::All => "All",
    }
}

struct PickerFooterHint {
    key: String,
    wide_label: String,
    compact_label: String,
    priority: u8,
}

fn render_picker_footer(
    frame: &mut crate::custom_terminal::Frame,
    area: Rect,
    state: &PickerState,
    list_height: u16,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }

    let separator = Rect::new(area.x, area.y, area.width, 1);
    render_picker_footer_separator(
        frame,
        separator,
        picker_footer_progress_label(state, list_height, area.width),
    );

    let lines = footer_hint_lines(state, area.width);
    for (idx, line) in lines.into_iter().enumerate() {
        let y = area.y.saturating_add(1 + idx as u16);
        if y >= area.bottom() {
            break;
        }
        frame.render_widget_ref(&line, Rect::new(area.x, y, area.width, 1));
    }
}

fn render_picker_footer_separator(
    frame: &mut crate::custom_terminal::Frame,
    area: Rect,
    progress_label: String,
) {
    if area.width == 0 {
        return;
    }

    let separator = "─".repeat(area.width as usize);
    frame.render_widget_ref(&Line::from(separator.dim()), area);

    let progress_width = UnicodeWidthStr::width(progress_label.as_str()) as u16;
    if progress_width < area.width {
        let percent_area = Rect::new(
            area.x + area.width - progress_width - 1,
            area.y,
            progress_width,
            1,
        );
        frame.render_widget_ref(
            &Line::from(progress_label.set_style(secondary_text_style())),
            percent_area,
        );
    }
}

fn picker_footer_progress_label(state: &PickerState, list_height: u16, width: u16) -> String {
    if state.directory_load_failed && !state.filtered_rows.is_empty() {
        return truncate_text(
            " Could not load older sessions. Try All. ",
            usize::from(width.saturating_sub(1)),
        );
    }
    let position = if state.filtered_rows.is_empty() {
        0
    } else {
        state.selected.saturating_add(1)
    };
    let total = if state.pagination.is_loading() {
        format!("{}…", state.filtered_rows.len())
    } else {
        state.filtered_rows.len().to_string()
    };
    let percent = picker_footer_percent(state, list_height);
    let labels = [
        format!(" {position} / {total} · {percent}% "),
        format!(" {position}/{total} · {percent}% "),
        format!(" {percent}% "),
    ];
    labels
        .into_iter()
        .find(|label| UnicodeWidthStr::width(label.as_str()) < width as usize)
        .unwrap_or_default()
}

fn picker_footer_percent(state: &PickerState, list_height: u16) -> u8 {
    if state.pagination.is_loading() {
        return state.frozen_footer_percent.unwrap_or_else(|| {
            if state.filtered_rows.is_empty() {
                0
            } else {
                picker_footer_scroll_percent(state, list_height)
            }
        });
    }

    picker_footer_scroll_percent(state, list_height)
}

fn picker_footer_scroll_percent(state: &PickerState, list_height: u16) -> u8 {
    if state.filtered_rows.is_empty() {
        return 100;
    }

    let content_rows = state.available_content_rows(list_height as usize);
    let total_height =
        state.rendered_height_between(/*start*/ 0, state.filtered_rows.len() - 1);
    let max_scroll = total_height.saturating_sub(content_rows);
    if max_scroll == 0 {
        return 100;
    }
    let remaining_height =
        state.rendered_height_between(state.scroll_top, state.filtered_rows.len() - 1);
    if remaining_height <= content_rows {
        return 100;
    }

    let skipped_height = if state.scroll_top == 0 {
        0
    } else {
        state.rendered_height_between(/*start*/ 0, state.scroll_top - 1)
    };
    (((skipped_height.min(max_scroll)) as f32 / max_scroll as f32) * 100.0).round() as u8
}

fn footer_hint_lines(state: &PickerState, width: u16) -> Vec<Line<'static>> {
    if state.is_transcript_loading() {
        let hints = [
            PickerFooterHint {
                key: "loading".to_string(),
                wide_label: String::from("transcript"),
                compact_label: String::from("transcript"),
                priority: 0,
            },
            PickerFooterHint {
                key: crate::key_hint::ctrl(KeyCode::Char('c')).display_label(),
                wide_label: String::from("quit"),
                compact_label: String::from("quit"),
                priority: 1,
            },
        ];
        let line = fit_footer_hints(&hints, FooterHintLabelMode::Wide, width)
            .or_else(|| fit_footer_hints(&hints, FooterHintLabelMode::Compact, width))
            .or_else(|| fit_footer_hints(&hints, FooterHintLabelMode::KeyOnly, width))
            .unwrap_or_default();
        return vec![line, Line::default()];
    }

    let action_label = if state.status == SessionStatus::Archived {
        "restore"
    } else {
        state.action.action_label()
    };
    let (esc_label, esc_compact_label) = if state.query.is_empty() {
        match state.launch_context {
            SessionPickerLaunchContext::Startup => ("start new", "new"),
            SessionPickerLaunchContext::ExistingSession { .. } => ("exit", "exit"),
        }
    } else {
        ("clear search", "clear")
    };
    let ctrl_c_label = match state.launch_context {
        SessionPickerLaunchContext::Startup => "quit",
        SessionPickerLaunchContext::ExistingSession { .. } => "exit",
    };
    let density_label = match state.density {
        SessionListDensity::Comfortable => "dense view",
        SessionListDensity::Dense => "comfortable view",
    };
    let density_compact_label = match state.density {
        SessionListDensity::Comfortable => "dense",
        SessionListDensity::Dense => "comfy",
    };
    let mut first_row_hints = Vec::new();
    if let Some(accept) = state.keymap.list.primary_hint(ListAction::Accept) {
        first_row_hints.push(PickerFooterHint {
            key: accept.display_label(),
            wide_label: action_label.to_string(),
            compact_label: action_label.to_string(),
            priority: 0,
        });
    }
    if !state.filtered_rows.is_empty() && state.archive_shortcut_available() {
        first_row_hints.push(PickerFooterHint {
            key: crate::key_hint::ctrl(KeyCode::Char('a')).display_label(),
            wide_label: String::from("archive"),
            compact_label: String::from("archive"),
            priority: 2,
        });
    }
    if let Some(cancel) = state.keymap.list.primary_hint(ListAction::Cancel) {
        first_row_hints.push(PickerFooterHint {
            key: cancel.display_label(),
            wide_label: esc_label.to_string(),
            compact_label: esc_compact_label.to_string(),
            priority: 1,
        });
    }
    first_row_hints.extend([
        PickerFooterHint {
            key: crate::key_hint::ctrl(KeyCode::Char('c')).display_label(),
            wide_label: ctrl_c_label.to_string(),
            compact_label: ctrl_c_label.to_string(),
            priority: 2,
        },
        PickerFooterHint {
            key: "tab".to_string(),
            wide_label: String::from("focus sort/filter"),
            compact_label: String::from("focus"),
            priority: 7,
        },
    ]);
    let option_keys = [ListAction::MoveLeft, ListAction::MoveRight]
        .into_iter()
        .filter_map(|action| state.keymap.list.primary_hint(action))
        .map(super::key_hint::ShortcutHint::display_label)
        .collect::<Vec<_>>()
        .join("/");
    if !option_keys.is_empty() {
        first_row_hints.push(PickerFooterHint {
            key: option_keys,
            wide_label: String::from("change option"),
            compact_label: String::from("option"),
            priority: 8,
        });
    }
    let mut second_row_hints = vec![
        PickerFooterHint {
            key: crate::key_hint::ctrl(KeyCode::Char('o')).display_label(),
            wide_label: density_label.to_string(),
            compact_label: density_compact_label.to_string(),
            priority: 3,
        },
        PickerFooterHint {
            key: crate::key_hint::ctrl(KeyCode::Char('t')).display_label(),
            wide_label: String::from("transcript"),
            compact_label: String::from("preview"),
            priority: 4,
        },
        PickerFooterHint {
            key: crate::key_hint::ctrl(KeyCode::Char('e')).display_label(),
            wide_label: String::from("expand"),
            compact_label: String::from("exp"),
            priority: 6,
        },
    ];
    let browse_keys = [ListAction::MoveUp, ListAction::MoveDown]
        .into_iter()
        .filter_map(|action| state.keymap.list.primary_hint(action))
        .map(super::key_hint::ShortcutHint::display_label)
        .collect::<Vec<_>>()
        .join("/");
    if !browse_keys.is_empty() {
        second_row_hints.push(PickerFooterHint {
            key: browse_keys,
            wide_label: String::from("browse"),
            compact_label: String::from("browse"),
            priority: 5,
        });
    }

    vec![
        hint_line_for_row(&first_row_hints, width),
        hint_line_for_row(&second_row_hints, width),
    ]
}

fn hint_line_for_row(hints: &[PickerFooterHint], width: u16) -> Line<'static> {
    if width >= FOOTER_COMPACT_BREAKPOINT
        && let Some(line) = fit_footer_hints(hints, FooterHintLabelMode::Wide, width)
    {
        return line;
    }
    if let Some(line) = fit_footer_hints(hints, FooterHintLabelMode::Compact, width) {
        return line;
    }
    let mut retained = (0..hints.len()).collect::<Vec<_>>();
    retained.sort_by_key(|idx| hints[*idx].priority);
    for mode in [FooterHintLabelMode::Compact, FooterHintLabelMode::KeyOnly] {
        for retain_count in (1..=retained.len()).rev() {
            let mut candidate_indices = retained[..retain_count].to_vec();
            candidate_indices.sort_unstable();
            let candidate = candidate_indices
                .iter()
                .map(|idx| &hints[*idx])
                .collect::<Vec<_>>();
            if let Some(line) = fit_footer_hint_refs(&candidate, mode, width) {
                return line;
            }
        }
    }
    Line::default()
}

fn render_transcript_loading_overlay(frame: &mut crate::custom_terminal::Frame, area: Rect) {
    if area.width == 0 || area.height == 0 {
        return;
    }

    let message = "Loading transcript…";
    let message_width = UnicodeWidthStr::width(message) as u16;
    let overlay_width = if area.width >= message_width.saturating_add(10) {
        message_width + 10
    } else {
        area.width
    };
    let overlay_height = if area.height >= 3 { 3 } else { 1 };
    let overlay = Rect::new(
        area.x + area.width.saturating_sub(overlay_width) / 2,
        area.y + area.height.saturating_sub(overlay_height) / 2,
        overlay_width,
        overlay_height,
    );
    let style = transcript_loading_overlay_style();
    for y in overlay.y..overlay.bottom() {
        for x in overlay.x..overlay.right() {
            frame.buffer[(x, y)].set_symbol(" ").set_style(style);
        }
    }

    let message = truncate_text(message, overlay.width as usize);
    let message_width = UnicodeWidthStr::width(message.as_str()) as u16;
    let line = Rect::new(
        overlay.x + overlay.width.saturating_sub(message_width) / 2,
        overlay.y + overlay.height / 2,
        message_width.min(overlay.width),
        1,
    );
    frame.render_widget_ref(&Line::from(message.bold()), line);
}

fn transcript_loading_overlay_style() -> Style {
    let Some(bg) = default_bg() else {
        return Style::default()
            .fg(Color::Reset)
            .bg(Color::Reset)
            .not_dim()
            .not_reversed();
    };
    let (overlay, alpha) = if is_light(bg) {
        ((0, 0, 0), 0.08)
    } else {
        ((255, 255, 255), 0.14)
    };
    let fill = best_color(blend(overlay, bg, alpha));
    Style::default()
        .bg(fill)
        .fg(readable_color_on(Color::Reset, Some(fill)))
        .not_dim()
        .not_reversed()
}

#[derive(Clone, Copy)]
enum FooterHintLabelMode {
    Wide,
    Compact,
    KeyOnly,
}

fn fit_footer_hints(
    hints: &[PickerFooterHint],
    mode: FooterHintLabelMode,
    width: u16,
) -> Option<Line<'static>> {
    let hint_refs = hints.iter().collect::<Vec<_>>();
    fit_footer_hint_refs(&hint_refs, mode, width)
}

fn fit_footer_hint_refs(
    hints: &[&PickerFooterHint],
    mode: FooterHintLabelMode,
    width: u16,
) -> Option<Line<'static>> {
    let gap_width = FOOTER_HINT_GAP;
    if footer_hints_width(hints, mode, gap_width) > width as usize {
        return None;
    }

    let mut spans = vec![
        " ".repeat(FOOTER_HINT_LEFT_PADDING)
            .set_style(footer_hint_label_style()),
    ];
    for (idx, hint) in hints.iter().enumerate() {
        if idx > 0 {
            spans.push(" ".repeat(gap_width).set_style(footer_hint_label_style()));
        }
        spans.extend(crate::key_hint::key_label_spans(&hint.key));
        let label = match mode {
            FooterHintLabelMode::Wide => Some(hint.wide_label.as_str()),
            FooterHintLabelMode::Compact => Some(hint.compact_label.as_str()),
            FooterHintLabelMode::KeyOnly => None,
        };
        if let Some(label) = label {
            spans.push(" ".set_style(footer_hint_label_style()));
            spans.push(label.to_string().set_style(footer_hint_label_style()));
        }
    }
    Some(spans.into())
}

fn footer_hints_width(
    hints: &[&PickerFooterHint],
    mode: FooterHintLabelMode,
    gap_width: usize,
) -> usize {
    FOOTER_HINT_LEFT_PADDING
        + hints
            .iter()
            .enumerate()
            .map(|(idx, hint)| {
                let label_width = match mode {
                    FooterHintLabelMode::Wide => {
                        1 + UnicodeWidthStr::width(hint.wide_label.as_str())
                    }
                    FooterHintLabelMode::Compact => {
                        1 + UnicodeWidthStr::width(hint.compact_label.as_str())
                    }
                    FooterHintLabelMode::KeyOnly => 0,
                };
                let hint_width = UnicodeWidthStr::width(hint.key.as_str()) + label_width;
                if idx == 0 {
                    hint_width
                } else {
                    hint_width + gap_width
                }
            })
            .sum::<usize>()
}

fn render_list(frame: &mut crate::custom_terminal::Frame, area: Rect, state: &PickerState) {
    if area.height == 0 {
        return;
    }
    Clear.render(area, frame.buffer);

    let rows = &state.filtered_rows;
    if rows.is_empty() {
        let message = render_empty_state_line(state);
        frame.render_widget_ref(&message, area);
        return;
    }

    let show_more_above = state.has_more_above();
    let show_more_below = state.has_more_below(area.height as usize);
    let content_area = Rect::new(
        area.x,
        area.y.saturating_add(u16::from(show_more_above)),
        area.width,
        area.height
            .saturating_sub(u16::from(show_more_above))
            .saturating_sub(u16::from(show_more_below)),
    );
    if show_more_above {
        frame.render_widget_ref(
            &more_line("↑ more"),
            Rect::new(area.x, area.y, area.width, 1),
        );
    }

    let start = state.scroll_top.min(rows.len().saturating_sub(1));
    let mut y = content_area.y;
    for (idx, row) in rows[start..].iter().enumerate() {
        if y >= content_area.y.saturating_add(content_area.height) {
            break;
        }
        let row_idx = start + idx;
        let is_selected = row_idx == state.selected;
        let is_expanded = is_selected
            && row.thread_id.is_some()
            && state.expanded_thread_id
                == row
                    .thread_id
                    .map(|id| (row.backend_id.unwrap_or(state.backend_id), id));
        let is_zebra = row_idx.is_multiple_of(2);
        for line in render_session_lines(row, state, is_selected, is_expanded, is_zebra, area.width)
        {
            if y >= content_area.y.saturating_add(content_area.height) {
                break;
            }
            frame.render_widget_ref(&line, Rect::new(area.x, y, area.width, 1));
            y = y.saturating_add(1);
        }
        if state.density == SessionListDensity::Comfortable
            && y < content_area.y.saturating_add(content_area.height)
            && start + idx + 1 < rows.len()
        {
            y = y.saturating_add(1);
        }
    }

    if state.pagination.is_loading() && y < content_area.y.saturating_add(content_area.height) {
        let loading_line: Line = vec![
            "  ".into(),
            "Loading older sessions…"
                .set_style(secondary_text_style())
                .italic(),
        ]
        .into();
        let rect = Rect::new(area.x, y, area.width, 1);
        frame.render_widget_ref(&loading_line, rect);
    }
    if show_more_below {
        let label = if state.pagination.is_loading() {
            "↓ loading more"
        } else {
            "↓ more"
        };
        frame.render_widget_ref(
            &more_line(label),
            Rect::new(
                area.x,
                area.y.saturating_add(area.height.saturating_sub(1)),
                area.width,
                1,
            ),
        );
    }
}

fn more_line(label: &'static str) -> Line<'static> {
    vec![
        label
            .fg(crate::style::accent_color_on(/*background*/ None))
            .not_dim(),
    ]
    .into()
}

fn render_session_lines(
    row: &Row,
    state: &PickerState,
    is_selected: bool,
    is_expanded: bool,
    is_zebra: bool,
    width: u16,
) -> Vec<Line<'static>> {
    match state.density {
        SessionListDensity::Comfortable => {
            render_comfortable_session_lines(row, state, is_selected, is_expanded, is_zebra, width)
        }
        SessionListDensity::Dense => {
            render_dense_session_lines(row, state, is_selected, is_expanded, is_zebra, width)
        }
    }
}

fn render_comfortable_session_lines(
    row: &Row,
    state: &PickerState,
    is_selected: bool,
    is_expanded: bool,
    is_zebra: bool,
    width: u16,
) -> Vec<Line<'static>> {
    let row_style = if is_selected {
        dense_selected_style()
    } else if is_zebra {
        dense_zebra_style()
    } else {
        Style::default()
    };
    let marker = selection_marker(is_selected, is_expanded);
    let unread = state.unread_revision(row).is_some();
    let title = state.label_style(row).render_text(
        row.display_preview(),
        (width as usize).saturating_sub(marker.width() + 2 * usize::from(unread)),
    );
    let title = session_title_span(title, row.thread_id, state.use_theme_colors, is_selected);
    let mut lines = vec![session_summary_line(
        vec![marker],
        title,
        unread,
        row_style,
        width,
    )];
    if is_expanded {
        lines.extend(render_transcript_preview_lines(row, state, width));
        return lines;
    }

    let reference = state.relative_time_reference.unwrap_or_else(Utc::now);
    let created = format_relative_time(reference, row.created_at);
    let updated = format_relative_time(reference, row.updated_at.or(row.created_at));
    let branch = row.git_branch.as_deref();
    let cwd = row
        .cwd
        .as_ref()
        .map(|path| format_directory_display(path, /*max_width*/ None));
    let show_cwd = state.filter_mode == SessionFilterMode::All
        || row
            .cwd
            .as_deref()
            .zip(state.local_filter_cwd.as_deref())
            .is_some_and(|(row_cwd, filter_cwd)| !paths_match(row_cwd, filter_cwd));
    let footer_lines = render_footer_lines(
        state.sort_key,
        &created,
        &updated,
        branch,
        cwd.as_deref(),
        show_cwd,
        width,
    );
    lines.extend(apply_session_row_background(footer_lines, row_style, width));
    lines
}

fn apply_session_row_background(
    lines: Vec<Line<'static>>,
    style: Style,
    width: u16,
) -> Vec<Line<'static>> {
    lines
        .into_iter()
        .map(|line| apply_line_background(line, style, width))
        .collect()
}

fn apply_line_background(mut line: Line<'static>, style: Style, width: u16) -> Line<'static> {
    let padding = (width as usize).saturating_sub(line.width());
    if padding > 0 {
        line.spans.push(" ".repeat(padding).set_style(style));
    }
    line.style = line.style.patch(style);
    for span in &mut line.spans {
        // Preserve each role's hue and weight, then resolve it against the painted row.
        span.style = style.patch(span.style);
        if style
            .add_modifier
            .contains(ratatui::style::Modifier::REVERSED)
        {
            span.style.fg = style.fg;
            span.style = span.style.reversed();
        } else {
            span.style.fg = Some(readable_color_on(
                span.style.fg.unwrap_or(Color::Reset),
                span.style.bg,
            ));
            span.style = span.style.not_reversed();
        }
    }
    line
}

fn render_dense_session_lines(
    row: &Row,
    state: &PickerState,
    is_selected: bool,
    is_expanded: bool,
    is_zebra: bool,
    width: u16,
) -> Vec<Line<'static>> {
    let marker = selection_marker(is_selected, is_expanded);
    let reference = state.relative_time_reference.unwrap_or_else(Utc::now);
    let created = format_relative_time(reference, row.created_at);
    let updated = format_relative_time(reference, row.updated_at.or(row.created_at));
    let date = match state.sort_key {
        ThreadSortKey::CreatedAt => created,
        ThreadSortKey::UpdatedAt | ThreadSortKey::RecencyAt | ThreadSortKey::SectionPosition => {
            updated
        }
    };
    let mut lines = vec![dense_summary_line(DenseSummaryInput {
        marker,
        date: &date,
        title: row.display_preview(),
        label_style: state.label_style(row),
        unread: state.unread_revision(row).is_some(),
        thread_id: row.thread_id,
        use_theme_colors: state.use_theme_colors,
        is_selected,
        is_zebra,
        width,
    })];
    if is_expanded {
        lines.extend(render_transcript_preview_lines(row, state, width));
    }
    lines
}

struct DenseSummaryInput<'a> {
    unread: bool,
    thread_id: Option<ThreadId>,
    use_theme_colors: bool,
    marker: Span<'static>,
    date: &'a str,
    title: &'a str,
    label_style: ThreadLabelStyle,
    is_selected: bool,
    is_zebra: bool,
    width: u16,
}

fn dense_summary_line(input: DenseSummaryInput<'_>) -> Line<'static> {
    let row_style = if input.is_selected {
        dense_selected_style()
    } else if input.is_zebra {
        dense_zebra_style()
    } else {
        Style::default()
    };
    let marker_width = input.marker.width();
    let available = (input.width as usize).saturating_sub(marker_width);
    let columns = dense_columns(available);
    let title_width = columns
        .title_width
        .saturating_sub(2 * usize::from(input.unread));
    let title = input
        .label_style
        .render_text(input.title, title_width.saturating_sub(1));
    let title = pad_dense_column(title, title_width);
    let title = session_title_span(
        title,
        input.thread_id,
        input.use_theme_colors,
        input.is_selected,
    );

    let spans = vec![
        input.marker,
        dense_column_text(input.date, columns.date_width).set_style(secondary_text_style()),
    ];
    session_summary_line(spans, title, input.unread, row_style, input.width)
}

/// Paint the title and metadata first so contrast adjustment preserves the fixed blue dot.
fn session_summary_line(
    mut prefix: Vec<Span<'static>>,
    title: Span<'static>,
    unread: bool,
    row_style: Style,
    width: u16,
) -> Line<'static> {
    let title_index = prefix.len();
    prefix.push(title);
    let mut line = apply_line_background(
        prefix.into(),
        row_style,
        width.saturating_sub(2 * u16::from(unread)),
    );
    if unread {
        line.spans.splice(
            title_index..title_index,
            [crate::style::task_marker(unread, row_style), " ".into()],
        );
    }
    line
}

struct DenseColumns {
    date_width: usize,
    title_width: usize,
}

fn dense_columns(width: usize) -> DenseColumns {
    let date_width = SESSION_META_DATE_WIDTH;
    DenseColumns {
        date_width,
        title_width: width.saturating_sub(date_width),
    }
}

fn dense_zebra_style() -> Style {
    dense_row_background_style(/*selected*/ false)
}

fn dense_selected_style() -> Style {
    selected_session_style()
}

fn dense_row_background_style(selected: bool) -> Style {
    let Some(bg) = default_bg() else {
        return Style::default();
    };
    let (overlay, alpha) = if is_light(bg) {
        ((0, 0, 0), if selected { 0.12 } else { 0.04 })
    } else {
        ((255, 255, 255), if selected { 0.12 } else { 0.055 })
    };
    Style::default().bg(best_color(blend(overlay, bg, alpha)))
}

fn dense_column_text(text: &str, width: usize) -> String {
    pad_dense_column(truncate_text(text, width.saturating_sub(1)), width)
}

fn pad_dense_column(text: String, width: usize) -> String {
    let padding = width.saturating_sub(UnicodeWidthStr::width(text.as_str()));
    format!("{text}{}", " ".repeat(padding))
}

fn selection_marker(is_selected: bool, is_expanded: bool) -> Span<'static> {
    match (is_selected, is_expanded) {
        (true, true) => "⌄ ".set_style(selected_session_style().bold()),
        (true, false) => "› ".set_style(selected_session_style()),
        (false, _) => "  ".into(),
    }
}

fn selected_session_style() -> Style {
    crate::style::selection_style()
}

fn session_title_span(
    title: String,
    thread_id: Option<ThreadId>,
    use_theme_colors: bool,
    is_selected: bool,
) -> Span<'static> {
    let title = if use_theme_colors && let Some(thread_id) = thread_id {
        title.fg(crate::thread_color::thread_color(thread_id))
    } else {
        title.into()
    };
    if is_selected { title.bold() } else { title }
}

fn render_footer_lines(
    sort_key: ThreadSortKey,
    created: &str,
    updated: &str,
    branch: Option<&str>,
    cwd: Option<&str>,
    show_cwd: bool,
    width: u16,
) -> Vec<Line<'static>> {
    let date = match sort_key {
        ThreadSortKey::CreatedAt => created,
        ThreadSortKey::UpdatedAt | ThreadSortKey::RecencyAt | ThreadSortKey::SectionPosition => {
            updated
        }
    };
    let mut parts = vec![FooterPart::Date(date.to_string())];
    if show_cwd {
        parts.push(FooterPart::Cwd(cwd.map(str::to_string)));
    }
    parts.push(FooterPart::Branch(branch.map(str::to_string)));
    pack_footer_parts(parts, width)
}

enum FooterPart {
    Date(String),
    Branch(Option<String>),
    Cwd(Option<String>),
}

impl FooterPart {
    fn text(&self) -> &str {
        match self {
            FooterPart::Date(text) => text,
            FooterPart::Branch(Some(text)) | FooterPart::Cwd(Some(text)) => text,
            FooterPart::Branch(None) => "no branch",
            FooterPart::Cwd(None) => "no cwd",
        }
    }

    fn prefix(&self) -> Option<&'static str> {
        match self {
            FooterPart::Date(_) => None,
            FooterPart::Branch(_) => Some(SESSION_META_BRANCH_ICON),
            FooterPart::Cwd(_) => Some(SESSION_META_CWD_ICON),
        }
    }
}

fn pack_footer_parts(parts: Vec<FooterPart>, width: u16) -> Vec<Line<'static>> {
    let available_width = width as usize;
    if available_width <= SESSION_META_INDENT_WIDTH {
        return Vec::new();
    }
    let cwd_width = cwd_column_width(available_width);
    let all_parts_width = footer_parts_width(&parts, cwd_width);
    if all_parts_width <= available_width {
        return vec![footer_line(parts, available_width, cwd_width)];
    }

    let mut lines = Vec::with_capacity(parts.len());
    let mut current_parts = Vec::new();
    for part in parts {
        let mut candidate_parts = std::mem::take(&mut current_parts);
        candidate_parts.push(part);
        if candidate_parts.len() > 1
            && footer_parts_width(&candidate_parts, cwd_width) > available_width
        {
            let previous_parts = candidate_parts
                .drain(..candidate_parts.len().saturating_sub(1))
                .collect();
            lines.push(footer_line(previous_parts, available_width, cwd_width));
        }
        current_parts = candidate_parts;
    }
    if !current_parts.is_empty() {
        lines.push(footer_line(current_parts, available_width, cwd_width));
    }
    lines
}

fn cwd_column_width(width: usize) -> usize {
    let available = width.saturating_sub(
        SESSION_META_INDENT_WIDTH + SESSION_META_DATE_WIDTH + 2 * SESSION_META_FIELD_GAP_WIDTH,
    );
    (available / 2).clamp(SESSION_META_MIN_CWD_WIDTH, SESSION_META_MAX_CWD_WIDTH)
}

fn footer_parts_width(parts: &[FooterPart], cwd_width: usize) -> usize {
    let content_width: usize = parts
        .iter()
        .enumerate()
        .map(|(idx, part)| footer_part_width(part, idx + 1 < parts.len(), cwd_width))
        .sum();
    SESSION_META_INDENT_WIDTH + content_width
}

fn footer_part_width(part: &FooterPart, padded: bool, cwd_width: usize) -> usize {
    let prefix_width = part.prefix().map_or(0, UnicodeWidthStr::width);
    let prefix_gap_width = usize::from(part.prefix().is_some() && !part.text().is_empty());
    let text_width = UnicodeWidthStr::width(part.text());
    let actual_width = prefix_width + prefix_gap_width + text_width;
    match part {
        FooterPart::Date(_) if padded => SESSION_META_DATE_WIDTH.max(actual_width),
        FooterPart::Cwd(_) if padded => cwd_width,
        _ => actual_width,
    }
}

fn footer_line(parts: Vec<FooterPart>, width: usize, cwd_width: usize) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = vec!["  ".into()];
    let mut remaining_width = width.saturating_sub(SESSION_META_INDENT_WIDTH);
    let part_count = parts.len();
    for (idx, part) in parts.into_iter().enumerate() {
        if idx > 0 {
            let gap_width = SESSION_META_FIELD_GAP_WIDTH.min(remaining_width);
            if gap_width > 0 {
                spans.push(" ".repeat(gap_width).set_style(secondary_text_style()));
                remaining_width = remaining_width.saturating_sub(gap_width);
            }
        }
        let padded = idx + 1 < part_count;
        let target_width = match part {
            FooterPart::Date(_) if padded => Some(SESSION_META_DATE_WIDTH),
            FooterPart::Cwd(_) if padded => Some(cwd_width),
            FooterPart::Date(_) | FooterPart::Branch(_) | FooterPart::Cwd(_) => None,
        };
        let used_width = push_footer_part(&mut spans, part, target_width, remaining_width);
        remaining_width = remaining_width.saturating_sub(used_width);
        if let Some(target_width) = target_width {
            let padding = target_width.saturating_sub(used_width);
            if padding > 0 {
                spans.push(" ".repeat(padding).set_style(secondary_text_style()));
                remaining_width = remaining_width.saturating_sub(padding);
            }
        }
    }
    spans.into()
}

fn push_footer_part(
    spans: &mut Vec<Span<'static>>,
    part: FooterPart,
    target_width: Option<usize>,
    available_width: usize,
) -> usize {
    let text = part.text().to_string();
    let Some(prefix) = part.prefix() else {
        let text = truncate_text(&text, available_width);
        let width = UnicodeWidthStr::width(text.as_str());
        spans.push(text.set_style(secondary_text_style()));
        return width;
    };

    let prefix_width = UnicodeWidthStr::width(prefix);
    if available_width <= prefix_width {
        let prefix = truncate_text(prefix, available_width);
        let width = UnicodeWidthStr::width(prefix.as_str());
        spans.push(prefix.set_style(secondary_text_style()));
        return width;
    }

    spans.push(prefix.set_style(secondary_text_style()));
    let mut used_width = prefix_width;
    if !text.is_empty() && used_width < available_width {
        spans.push(" ".set_style(secondary_text_style()));
        used_width += 1;
    }
    let text_width = target_width
        .unwrap_or(available_width)
        .saturating_sub(used_width)
        .min(available_width.saturating_sub(used_width));
    let text = truncate_text(&text, text_width);
    let rendered_text_width = UnicodeWidthStr::width(text.as_str());
    match part {
        FooterPart::Branch(None) | FooterPart::Cwd(None) => {
            spans.push(text.set_style(secondary_text_style()).italic())
        }
        _ => spans.push(text.set_style(secondary_text_style())),
    }
    used_width + rendered_text_width
}

fn render_transcript_preview_lines(
    row: &Row,
    state: &PickerState,
    width: u16,
) -> Vec<Line<'static>> {
    let mut details = render_expanded_session_details(row, state, width);
    let Some(thread_id) = row.thread_id else {
        return details;
    };
    let preview_lines = match state
        .transcript_previews
        .get(&(row.backend_id.unwrap_or(state.backend_id), thread_id))
    {
        Some(TranscriptPreviewState::Loading) => {
            vec![
                vec![
                    "  │ ".set_style(secondary_text_style()),
                    "Loading recent transcript..."
                        .set_style(secondary_text_style())
                        .italic(),
                ]
                .into(),
            ]
        }
        Some(TranscriptPreviewState::Failed) => vec![
            vec![
                "  │ ".set_style(secondary_text_style()),
                "Could not load transcript preview"
                    .set_style(crate::style::status_style(
                        crate::style::StatusTone::Failure,
                    ))
                    .italic(),
            ]
            .into(),
        ],
        Some(TranscriptPreviewState::Loaded(lines)) => {
            render_conversation_preview_lines(lines, width, row.cwd.as_deref())
        }
        None => Vec::new(),
    };
    details.extend(preview_lines);
    details
}

fn render_expanded_session_details(
    row: &Row,
    state: &PickerState,
    width: u16,
) -> Vec<Line<'static>> {
    let reference = state.relative_time_reference.unwrap_or_else(Utc::now);
    let session = match (row.thread_name.as_deref(), row.thread_id) {
        (Some(thread_name), Some(thread_id)) => format!("{thread_name} ({thread_id})"),
        (Some(thread_name), None) => thread_name.to_string(),
        (None, Some(thread_id)) => thread_id.to_string(),
        (None, None) => "-".to_string(),
    };
    let session_label_style = row
        .thread_name
        .as_ref()
        .map_or(ThreadLabelStyle::Plain, |_| state.label_style(row));
    let directory = row
        .cwd
        .as_ref()
        .map(|path| format_directory_display(path, /*max_width*/ None))
        .unwrap_or_else(|| "-".to_string());
    let branch = format!(
        "{SESSION_META_BRANCH_ICON} {}",
        row.git_branch.as_deref().unwrap_or("no branch")
    );

    vec![
        expanded_detail_line_with("Session:", width, |value_width| {
            session_label_style.render_text(&session, value_width)
        }),
        expanded_time_detail_line(
            "Created:",
            reference,
            row.created_at,
            width,
            state.clock_format,
        ),
        expanded_time_detail_line(
            "Updated:",
            reference,
            row.updated_at.or(row.created_at),
            width,
            state.clock_format,
        ),
        expanded_detail_line("Directory:", &directory, width),
        expanded_detail_line("Branch:", &branch, width),
        vec!["  │".set_style(secondary_text_style())].into(),
        vec![
            "  │ ".set_style(secondary_text_style()),
            "Conversation:".set_style(secondary_text_style()),
        ]
        .into(),
    ]
}

fn render_conversation_preview_lines(
    lines: &[TranscriptPreviewLine],
    width: u16,
    cwd: Option<&Path>,
) -> Vec<Line<'static>> {
    if lines.is_empty() {
        return vec![
            vec![
                "  └ ".set_style(secondary_text_style()),
                "No transcript preview available"
                    .set_style(secondary_text_style())
                    .italic(),
            ]
            .into(),
        ];
    }

    let mut rendered = Vec::new();
    for line in lines {
        rendered.extend(render_transcript_content_lines(line, width, cwd));
    }
    let rendered_len = rendered.len();
    rendered
        .into_iter()
        .enumerate()
        .map(|(idx, line)| {
            let prefix = if idx + 1 == rendered_len {
                "  └ "
            } else {
                "  │ "
            };
            prefix_transcript_line(prefix, line)
        })
        .collect()
}

fn render_transcript_content_lines(
    line: &TranscriptPreviewLine,
    width: u16,
    cwd: Option<&Path>,
) -> Vec<Line<'static>> {
    let content_width = width.saturating_sub(4) as usize;
    let lines = match line.speaker {
        TranscriptPreviewSpeaker::User => vec![conversation_content_line(
            Line::from(line.text.clone()),
            conversation_user_style(),
        )],
        TranscriptPreviewSpeaker::Assistant => {
            let mut lines = render_assistant(
                &line.text,
                /*width*/ None,
                cwd,
                &|_| false,
                crate::markdown_render::ListSpacing::AfterMultiline,
            )
            .lines
            .into_iter()
            .map(|line| line.line)
            .collect::<Vec<_>>();
            for line in &mut lines {
                *line = conversation_content_line(line.clone(), conversation_assistant_style());
            }
            lines
        }
    };
    adaptive_wrap_lines(lines, RtOptions::new(content_width.max(/*other*/ 1)))
}

fn conversation_content_line(mut line: Line<'static>, style: Style) -> Line<'static> {
    line.style = line.style.patch(style);
    for span in &mut line.spans {
        span.style = span.style.patch(style);
    }
    line
}

fn prefix_transcript_line(prefix: &'static str, line: Line<'static>) -> Line<'static> {
    let mut spans = vec![prefix.set_style(transcript_prefix_style(&line))];
    spans.extend(line.spans);
    Line::from(spans).style(line.style)
}

fn transcript_prefix_style(line: &Line<'_>) -> Style {
    let style = line
        .spans
        .iter()
        .find(|span| !span.content.trim().is_empty())
        .map(|span| line.style.patch(span.style))
        .unwrap_or(line.style);
    connector_style_from_content(style)
}

fn connector_style_from_content(style: Style) -> Style {
    Style {
        fg: style.fg,
        bg: style.bg,
        ..Style::default()
    }
}

fn conversation_assistant_style() -> Style {
    secondary_text_style()
}

fn conversation_user_style() -> Style {
    Style::default()
        .fg(readable_color_on(Color::Reset, /*background*/ None))
        .not_dim()
        .italic()
}

fn expanded_detail_line(label: &'static str, value: &str, width: u16) -> Line<'static> {
    expanded_detail_line_with(label, width, |value_width| {
        truncate_text(value, value_width)
    })
}

fn expanded_detail_line_with(
    label: &'static str,
    width: u16,
    render_value: impl FnOnce(usize) -> String,
) -> Line<'static> {
    const LABEL_WIDTH: usize = 10;
    let value_width = usize::from(width)
        .saturating_sub("  │ ".width() + LABEL_WIDTH + "  ".width())
        .max(1);
    vec![
        "  │ ".set_style(secondary_text_style()),
        format!("{label:<LABEL_WIDTH$}").set_style(secondary_text_style()),
        "  ".set_style(secondary_text_style()),
        render_value(value_width).into(),
    ]
    .into()
}

fn expanded_time_detail_line(
    label: &'static str,
    reference: DateTime<Utc>,
    ts: Option<DateTime<Utc>>,
    width: u16,
    clock_format: ClockFormat,
) -> Line<'static> {
    let Some(ts) = ts else {
        return expanded_detail_line(label, "-", width);
    };
    let value = format!(
        "{} · {}",
        format_relative_time_long(reference, ts),
        format_timestamp(ts, clock_format)
    );
    expanded_detail_line(label, &value, width)
}

pub(crate) fn format_relative_time(reference: DateTime<Utc>, ts: Option<DateTime<Utc>>) -> String {
    let Some(ts) = ts else {
        return "-".to_string();
    };
    let seconds = (reference - ts).num_seconds().max(0);
    if seconds == 0 {
        return "now".to_string();
    }
    if seconds < 60 {
        return format!("{seconds}s ago");
    }
    let minutes = seconds / 60;
    if minutes < 60 {
        return format!("{minutes}m ago");
    }
    let hours = minutes / 60;
    if hours < 24 {
        return format!("{hours}h ago");
    }
    let days = hours / 24;
    format!("{days}d ago")
}

fn format_relative_time_long(reference: DateTime<Utc>, ts: DateTime<Utc>) -> String {
    let seconds = (reference - ts).num_seconds().max(0);
    if seconds == 0 {
        return "now".to_string();
    }
    if seconds < 60 {
        return plural_time(seconds, "second");
    }
    let minutes = seconds / 60;
    if minutes < 60 {
        return plural_time(minutes, "minute");
    }
    let hours = minutes / 60;
    if hours < 24 {
        return plural_time(hours, "hour");
    }
    plural_time(hours / 24, "day")
}

fn plural_time(value: i64, unit: &str) -> String {
    if value == 1 {
        format!("1 {unit} ago")
    } else {
        format!("{value} {unit}s ago")
    }
}

fn format_timestamp(ts: DateTime<Utc>, clock_format: ClockFormat) -> String {
    ts.format(match clock_format {
        ClockFormat::TwelveHour => "%Y-%m-%d %-I:%M:%S %p",
        ClockFormat::TwentyFourHour => "%Y-%m-%d %H:%M:%S",
    })
    .to_string()
}

pub(crate) fn loading_sessions_line() -> Line<'static> {
    Line::from(
        "Loading sessions…"
            .set_style(secondary_text_style())
            .italic(),
    )
}

fn render_empty_state_line(state: &PickerState) -> Line<'static> {
    if state.directory_load_failed {
        return Line::from("Could not load sessions. Switch to All to see other backends.".red());
    }
    if !state.query.is_empty() {
        if state.search_state.is_active()
            || (state.pagination.is_loading() && state.pagination.next_cursor.is_some())
        {
            return vec!["Searching…".set_style(secondary_text_style()).italic()].into();
        }
        if state.pagination.reached_scan_cap {
            let msg = format!(
                "Search scanned first {} sessions; more may exist",
                state.pagination.num_scanned_files
            );
            return vec![Span::from(msg).set_style(secondary_text_style()).italic()].into();
        }
        return vec![
            "No results for your search"
                .set_style(secondary_text_style())
                .italic(),
        ]
        .into();
    }

    if state.pagination.is_loading() {
        if state.all_rows.is_empty() && state.pagination.num_scanned_files == 0 {
            return loading_sessions_line();
        }
        return vec![
            "Loading older sessions…"
                .set_style(secondary_text_style())
                .italic(),
        ]
        .into();
    }

    vec!["No sessions yet".set_style(secondary_text_style()).italic()].into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;
    use codex_app_server_protocol::ThreadItem;
    use codex_app_server_protocol::ThreadItemPayload;
    use codex_app_server_protocol::ThreadSourceKind;
    use codex_config::CONFIG_TOML_FILE;
    use codex_protocol::ThreadId;
    use codex_utils_absolute_path::test_support::PathBufExt;
    use codex_utils_absolute_path::test_support::test_path_buf;

    use crossterm::event::KeyCode;
    use crossterm::event::KeyEvent;
    use crossterm::event::KeyModifiers;
    use insta::assert_snapshot;
    use pretty_assertions::assert_eq;
    use std::path::Path;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::Mutex;
    use tempfile::tempdir;

    #[tokio::test]
    async fn cloud_picker_pages_send_desktop_originators() {
        use codex_app_server_client::AppServerClient;
        use codex_app_server_client::CloudClient;
        use codex_app_server_client::CloudOperation;
        use codex_app_server_protocol::ClientRequest;
        use serde_json::json;

        let (client, mut commands, _events) = CloudClient::channel(/*capacity*/ 1);
        let mut session = AppServerSession::new(
            BackendId::new(),
            AppServerClient::Cloud(client),
            crate::ThreadParamsMode::Cloud,
        );
        for (cursor, status) in [
            (None, SessionStatus::Active),
            (Some("next"), SessionStatus::Archived),
        ] {
            let params = thread_list_params(
                cursor.map(str::to_string),
                /*cwd_filter*/ None,
                status,
                ProviderFilter::All,
                ThreadSortKey::UpdatedAt,
                /*include_non_interactive*/ false,
                /*use_state_db_only*/ false,
            );
            let expected = ThreadListParams {
                originators: Some(vec![
                    "codex_cloud".to_string(),
                    "codex_work_cca".to_string(),
                ]),
                ..params.clone()
            };
            let serve_page = async {
                let command =
                    tokio::time::timeout(std::time::Duration::from_secs(10), commands.recv())
                        .await
                        .expect("cloud picker page timed out")
                        .expect("cloud picker request channel closed");
                let CloudOperation::Request(request) = command.operation else {
                    panic!("expected a Cloud request");
                };
                let ClientRequest::ThreadList { params, .. } = *request else {
                    panic!("expected thread/list");
                };
                assert_eq!(params, expected);
                command
                    .response
                    .send(Ok(Ok(json!({"data": [], "nextCursor": "next"}))))
                    .unwrap();
            };
            let (page, ()) = tokio::join!(load_app_server_page(&mut session, params), serve_page);
            assert!(
                matches!(page.unwrap().next_cursor, Some(PageCursor::AppServer(cursor)) if cursor == "next")
            );
        }
    }

    pub(super) fn page(
        rows: Vec<Row>,
        next_cursor: Option<&str>,
        num_scanned_files: usize,
        reached_scan_cap: bool,
    ) -> PickerPage {
        PickerPage {
            rows,
            read_states: HashMap::new(),
            history_modes: HashMap::new(),
            next_cursor: next_cursor.map(|cursor| PageCursor::AppServer(cursor.to_string())),
            num_scanned_files,
            reached_scan_cap,
        }
    }

    fn page_only_loader(loader: impl Fn(PageLoadRequest) + Send + Sync + 'static) -> PickerLoader {
        Arc::new(move |request| {
            if let PickerLoadRequest::Page(request) = request {
                loader(request);
            }
        })
    }

    async fn deliver_page(
        state: &mut PickerState,
        request: &PageLoadRequest,
        page: std::io::Result<PickerPage>,
    ) {
        state
            .handle_background_event(BackgroundEvent::Page {
                request_token: request.request_token,
                search_token: request.search_token,
                mode: request.mode,
                page,
            })
            .await
            .expect("page event");
    }

    fn ok_page(rows: Vec<Row>, next_cursor: Option<&str>) -> std::io::Result<PickerPage> {
        let n = rows.len();
        Ok(page(rows, next_cursor, n, /*reached_scan_cap*/ false))
    }

    pub(super) fn make_row(path: &str, ts: &str, preview: &str) -> Row {
        let timestamp = parse_timestamp_str(ts).expect("timestamp should parse");
        Row {
            backend_id: None,
            history_mode: None,
            path: Some(PathBuf::from(path)),
            preview: preview.to_string(),
            thread_id: None,
            thread_name: None,
            created_at: Some(timestamp),
            updated_at: Some(timestamp),
            cwd: None,
            git_branch: None,
        }
    }

    pub(super) fn local_db_first_state() -> (PickerState, Arc<Mutex<Vec<PageLoadRequest>>>) {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let request_sink = Arc::clone(&requests);
        let loader = page_only_loader(move |request| {
            request_sink.lock().unwrap().push(request);
        });
        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ true,
            /*filter_cwd*/ None,
            SessionPickerAction::Resume,
        );
        state.initial_page_mode = PageLoadMode::StateDbOnly;
        (state, requests)
    }

    fn footer_lines_text(state: &PickerState, width: u16) -> String {
        footer_hint_lines(state, width)
            .into_iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn footer_snapshot(state: &PickerState, width: u16, list_height: u16) -> String {
        use crate::custom_terminal::Terminal;
        use crate::test_backend::VT100Backend;

        let backend = VT100Backend::new(width, /*height*/ 4);
        let mut terminal = Terminal::with_options(backend).expect("terminal");
        terminal.set_viewport_area(Rect::new(0, 0, width, 4));

        {
            let mut frame = terminal.get_frame();
            let area = frame.area();
            render_picker_footer(&mut frame, area, state, list_height);
        }
        terminal.flush().expect("flush");

        terminal
            .backend()
            .to_string()
            .lines()
            .map(str::trim_end)
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub(super) fn render_picker_list(state: &PickerState, width: u16, height: u16) -> String {
        use crate::custom_terminal::Terminal;
        use crate::test_backend::VT100Backend;

        let backend = VT100Backend::new(width, height);
        let mut terminal = Terminal::with_options(backend).expect("terminal");
        terminal.set_viewport_area(Rect::new(0, 0, width, height));
        {
            let mut frame = terminal.get_frame();
            let area = frame.area();
            render_list(&mut frame, area, state);
        }
        terminal.flush().expect("flush");
        terminal.backend().to_string()
    }

    #[test]
    fn row_display_preview_prefers_thread_name() {
        let row = Row {
            backend_id: None,
            history_mode: None,
            path: Some(PathBuf::from("/tmp/a.jsonl")),
            preview: String::from("first message"),
            thread_id: None,
            thread_name: Some(String::from("My session")),
            created_at: None,
            updated_at: None,
            cwd: None,
            git_branch: None,
        };

        assert_eq!(row.display_preview(), "My session");
    }

    #[tokio::test]
    async fn linked_worktree_sessions_follow_directory_scope() {
        let root = tempfile::tempdir().expect("temporary repository");
        let primary = root.path().join("primary");
        let linked = root.path().join("linked");
        let admin = primary.join(".git/worktrees/linked");
        std::fs::create_dir_all(&admin).unwrap();
        std::fs::create_dir_all(&linked).unwrap();
        std::fs::write(primary.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(admin.join("commondir"), "../..").unwrap();
        std::fs::write(
            admin.join("gitdir"),
            linked.join(".git").display().to_string(),
        )
        .unwrap();
        std::fs::write(linked.join(".git"), format!("gitdir: {}", admin.display())).unwrap();
        let primary = dunce::canonicalize(primary).unwrap();
        let linked = dunce::canonicalize(linked).unwrap();
        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            page_only_loader(|_| {}),
            ProviderFilter::MatchDefault("openai".to_string()),
            /*show_all*/ false,
            Some(primary.clone()),
            SessionPickerAction::Resume,
        );
        let mut row = make_row("session.jsonl", "2025-01-01T00:00:00Z", "Linked session");
        row.cwd = Some(linked.clone());
        let single = ThreadListCwdFilter::One(primary.display().to_string());
        state.repo_filter_available = local_repo_filter_available(&primary);
        state.start_initial_load();
        state.ingest_page(page(
            vec![row.clone()],
            /*next_cursor*/ None,
            /*num_scanned_files*/ 1,
            /*reached_scan_cap*/ false,
        ));
        assert!(state.filtered_rows.is_empty());
        state.change_filter_mode(ToolbarValueDirection::Next);
        state.ingest_page(page(
            vec![row.clone()],
            /*next_cursor*/ None,
            /*num_scanned_files*/ 1,
            /*reached_scan_cap*/ false,
        ));
        assert_eq!(state.filtered_rows, vec![row.clone()]);
        state
            .pagination
            .finish_load(state.next_request_token - 1)
            .expect("initial page completed");
        state.relative_time_reference =
            Some(parse_timestamp_str("2025-01-02T00:00:00Z").expect("fixed time"));
        // The retained row was filtered using its real checkout path; use a stable
        // display path so the snapshot is independent of the temporary directory.
        state.filtered_rows[0].cwd = Some(PathBuf::from("/repo/linked"));
        state.update_viewport(/*rows*/ 12, /*width*/ 100);
        assert_snapshot!(
            "resume_picker_linked_worktree",
            render_picker_list(&state, /*width*/ 100, /*height*/ 12)
        );
        assert_eq!(
            repository_cwd_filter(&primary, /*uses_remote_filesystem*/ false),
            ThreadListCwdFilter::Many(vec![
                primary.display().to_string(),
                linked.display().to_string(),
            ])
        );
        assert_eq!(
            repository_cwd_filter(&primary, /*uses_remote_filesystem*/ true),
            single
        );
        let config = crate::legacy_core::config::ConfigBuilder::default()
            .codex_home(root.path().to_path_buf())
            .build()
            .await
            .unwrap();
        for (filename_ts, timestamp, cwd) in [
            ("2025-01-02T10-00-00", "2025-01-02T10:00:00Z", &primary),
            ("2025-01-02T11-00-00", "2025-01-02T11:00:00Z", &linked),
        ] {
            crate::tests::write_session_rollout(
                root.path(),
                filename_ts,
                timestamp,
                "picker session",
                &config.model_provider_id,
                cwd,
            )
            .expect("persist CLI session");
        }
        let app_server = crate::start_embedded_app_server_for_picker(&config)
            .await
            .expect("start local app-server");
        let backend_id = app_server.backend_id();
        let request_handle = app_server.request_handle();
        let (bg_tx, mut bg_rx) = mpsc::unbounded_channel();
        let loader = spawn_app_server_page_loader(
            /*uses_remote_filesystem*/ false,
            app_server,
            request_handle,
            /*include_non_interactive*/ false,
            RawReasoningVisibility::Hidden,
            Some(config.clone()),
            bg_tx,
        );
        let mut live_picker = PickerState::new(
            backend_id,
            FrameRequester::test_dummy(),
            loader.loader.clone(),
            ProviderFilter::MatchDefault(config.model_provider_id.clone()),
            /*show_all*/ false,
            Some(primary.clone()),
            SessionPickerAction::Resume,
        );
        live_picker.local_filter_cwd = Some(primary.clone());
        live_picker.start_initial_load();
        while live_picker.pagination.is_loading() {
            let event = tokio::time::timeout(std::time::Duration::from_secs(10), bg_rx.recv())
                .await
                .expect("app-server page response")
                .expect("page event");
            live_picker
                .handle_background_event(event)
                .await
                .expect("ingest app-server page");
        }
        assert!(
            live_picker
                .filtered_rows
                .iter()
                .all(|row| row.cwd.as_deref() == Some(primary.as_path()))
        );
        live_picker.filter_mode = SessionFilterMode::Repo;
        live_picker.start_initial_load();
        while live_picker.pagination.is_loading() {
            let event = tokio::time::timeout(std::time::Duration::from_secs(10), bg_rx.recv())
                .await
                .expect("app-server repo page response")
                .expect("repo page event");
            live_picker
                .handle_background_event(event)
                .await
                .expect("ingest app-server repo page");
        }
        let linked_index = live_picker
            .filtered_rows
            .iter()
            .position(|row| row.cwd.as_deref() == Some(linked.as_path()))
            .unwrap_or_else(|| panic!("linked session missing from {:?}", live_picker.all_rows));
        live_picker.selected = linked_index;
        let linked_id = live_picker.filtered_rows[linked_index]
            .thread_id
            .expect("listed linked session id");
        let accept = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        assert!(matches!(
            live_picker.handle_key(accept).await.expect("resume selection"),
            Some(SessionSelection::Resume(SessionTarget { thread_id, .. })) if thread_id == linked_id
        ));
        live_picker.action = SessionPickerAction::Fork;
        assert!(matches!(
            live_picker.handle_key(accept).await.expect("fork selection"),
            Some(SessionSelection::Fork(SessionTarget { thread_id, .. })) if thread_id == linked_id
        ));
        drop(live_picker);
        drop(bg_rx);
        loader.task.await.unwrap();
        let local = crate::latest_session_lookup_params(
            /*model_providers*/ None,
            Some(&primary),
            /*include_non_interactive*/ false,
            crate::LatestSessionLookupMode::StateDbOnly,
        );
        assert_eq!(local.cwd, Some(single.clone()));
        assert_eq!(
            crate::latest_session_lookup_params(
                /*model_providers*/ None,
                Some(&primary),
                /*include_non_interactive*/ false,
                crate::LatestSessionLookupMode::StateDbOnly,
            ),
            local
        );
        std::fs::remove_file(linked.join(".git")).unwrap();
        state.set_query("Linked".to_string());
        assert_eq!(state.filtered_rows, vec![row.clone()]);
        state.start_initial_load();
        state.ingest_page(page(
            vec![row.clone()],
            /*next_cursor*/ None,
            /*num_scanned_files*/ 1,
            /*reached_scan_cap*/ false,
        ));
        assert!(state.filtered_rows.is_empty());
        state.filter_mode = SessionFilterMode::All;
        state.apply_filter();
        assert_eq!(state.filtered_rows, vec![row.clone()]);
        state.filter_mode = SessionFilterMode::Cwd;
        state.local_filter_cwd =
            local_picker_cwd_filter(&Some(primary), /*uses_remote_filesystem*/ true);
        assert_eq!(state.local_filter_cwd, None);
        state.apply_filter();
        assert_eq!(state.filtered_rows, vec![row]);
    }

    #[test]
    fn local_picker_thread_list_params_include_cwd_filter() {
        let cwd_filter = picker_cwd_filter(
            Path::new("/tmp/project"),
            /*show_all*/ false,
            /*uses_remote_workspace*/ false,
            /*remote_cwd_override*/ None,
        );
        let params = thread_list_params(
            Some(String::from("cursor-1")),
            cwd_filter.map(|cwd| ThreadListCwdFilter::One(cwd.to_string_lossy().into_owned())),
            SessionStatus::Active,
            ProviderFilter::MatchDefault(String::from("openai")),
            ThreadSortKey::UpdatedAt,
            /*include_non_interactive*/ false,
            /*use_state_db_only*/ true,
        );

        assert_eq!(
            params.cwd,
            Some(ThreadListCwdFilter::One(String::from("/tmp/project")))
        );
        assert!(params.use_state_db_only);
    }

    #[tokio::test]
    async fn local_db_first_treats_empty_later_page_as_end_of_db_listing() {
        let (mut state, requests) = local_db_first_state();
        state.start_initial_load();
        let db_request = requests.lock().unwrap()[0].clone();
        deliver_page(
            &mut state,
            &db_request,
            ok_page(
                vec![make_row(
                    "/tmp/indexed.jsonl",
                    "2025-01-03T00:00:00Z",
                    "indexed metadata",
                )],
                Some("db-cursor"),
            ),
        )
        .await;

        state.maybe_load_more_for_scroll();
        let later_db_request = requests.lock().unwrap()[1].clone();
        assert_eq!(later_db_request.mode, PageLoadMode::StateDbOnly);
        deliver_page(
            &mut state,
            &later_db_request,
            ok_page(Vec::new(), /*next_cursor*/ None),
        )
        .await;

        assert_eq!(requests.lock().unwrap().len(), 2);
        assert_eq!(state.all_rows[0].preview, "indexed metadata");
        assert!(state.pagination.next_cursor.is_none());
    }

    #[tokio::test]
    async fn local_db_first_falls_back_when_initial_db_page_is_empty() {
        let (mut state, requests) = local_db_first_state();
        state.start_initial_load();
        let db_request = requests.lock().unwrap()[0].clone();
        deliver_page(
            &mut state,
            &db_request,
            ok_page(Vec::new(), /*next_cursor*/ None),
        )
        .await;

        let fallback_request = requests.lock().unwrap()[1].clone();
        assert_eq!(fallback_request.mode, PageLoadMode::StoreDefault);
        assert!(fallback_request.cursor.is_none());
        state.relative_time_reference =
            Some(parse_timestamp_str("2025-01-04T00:00:00Z").expect("timestamp"));
        state.update_viewport(/*rows*/ 12, /*width*/ 80);
        let render_state = |state: &PickerState| {
            use crate::custom_terminal::Terminal;
            use crate::test_backend::VT100Backend;

            let backend = VT100Backend::new(/*width*/ 80, /*height*/ 12);
            let mut terminal = Terminal::with_options(backend).expect("terminal");
            terminal.set_viewport_area(Rect::new(
                /*x*/ 0, /*y*/ 0, /*width*/ 80, /*height*/ 12,
            ));
            {
                let mut frame = terminal.get_frame();
                let area = frame.area();
                render_list(&mut frame, area, state);
            }
            terminal.flush().expect("flush");
            terminal.backend().to_string()
        };
        let loading_snapshot = render_state(&state);

        deliver_page(
            &mut state,
            &fallback_request,
            ok_page(
                vec![
                    make_row(
                        "/tmp/first.jsonl",
                        "2025-01-03T00:00:00Z",
                        "first store result",
                    ),
                    make_row(
                        "/tmp/repaired.jsonl",
                        "2025-01-03T00:00:00Z",
                        "repaired store result",
                    ),
                    make_row(
                        "/tmp/third.jsonl",
                        "2025-01-03T00:00:00Z",
                        "third store result",
                    ),
                ],
                /*next_cursor*/ None,
            ),
        )
        .await;

        assert_eq!(
            state
                .all_rows
                .iter()
                .map(|row| row.preview.as_str())
                .collect::<Vec<_>>(),
            vec![
                "first store result",
                "repaired store result",
                "third store result"
            ]
        );
        assert_eq!(state.pagination.num_scanned_files, 3);
        let repaired_snapshot = render_state(&state);
        assert_snapshot!(
            "resume_picker_db_fallback_transition",
            format!(
                "---- loading fallback ----\n{loading_snapshot}\n---- repaired results ----\n{repaired_snapshot}"
            )
        );
        state.pagination.complete_page(
            Some(PageCursor::AppServer("fallback-next".to_string())),
            /*num_scanned_files*/ 0,
            /*reached_scan_cap*/ false,
        );
        assert!(matches!(
            state.pagination.next_page(),
            Some((_, PageLoadMode::StoreDefault))
        ));
    }

    #[tokio::test]
    async fn local_db_first_accepts_db_thread_id_and_latest_history_mode() {
        let (mut state, requests) = local_db_first_state();
        state.start_initial_load();
        let db_request = requests.lock().unwrap()[0].clone();
        let thread_id = ThreadId::new();
        let mut row = make_row(
            "/tmp/missing-rollout.jsonl",
            "2025-01-01T00:00:00Z",
            "indexed metadata",
        );
        row.thread_id = Some(thread_id);
        row.cwd = Some(PathBuf::from("/tmp/saved-cwd"));
        let mut listed_page = ok_page(vec![row], /*next_cursor*/ None)
            .expect("indexed thread page should be available");
        listed_page
            .history_modes
            .insert(thread_id, ThreadHistoryMode::Legacy);
        deliver_page(&mut state, &db_request, Ok(listed_page)).await;

        let mut updated_row = make_row(
            "/tmp/missing-rollout.jsonl",
            "2025-01-02T00:00:00Z",
            "updated indexed metadata",
        );
        updated_row.thread_id = Some(thread_id);
        updated_row.cwd = Some(PathBuf::from("/tmp/saved-cwd"));
        let mut updated_page = ok_page(vec![updated_row], /*next_cursor*/ None)
            .expect("updated indexed thread page should be available");
        updated_page
            .history_modes
            .insert(thread_id, ThreadHistoryMode::Paginated);
        state.ingest_page(updated_page);

        let selection = state
            .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .await
            .expect("enter should not abort the picker");
        assert!(matches!(
            selection,
            Some(SessionSelection::Resume(SessionTarget {
                thread_id: selected_thread_id,
                cwd: Some(cwd),
                history_mode: Some(ThreadHistoryMode::Paginated),
                ..
            })) if selected_thread_id == thread_id && cwd == Path::new("/tmp/saved-cwd")
        ));
    }

    #[test]
    fn row_search_matches_metadata_fields() {
        let thread_id =
            ThreadId::from_string("019dabc1-0ef5-7431-b81c-03037f51f62c").expect("thread id");
        let row = Row {
            backend_id: None,
            history_mode: None,
            path: Some(PathBuf::from("/tmp/a.jsonl")),
            preview: String::from("first message"),
            thread_id: Some(thread_id),
            thread_name: Some(String::from("My session")),
            created_at: None,
            updated_at: None,
            cwd: Some(PathBuf::from("/tmp/codex-session-picker")),
            git_branch: Some(String::from("fcoury/session-picker")),
        };

        assert!(row.matches_query("session-picker"));
        assert!(row.matches_query("fcoury"));
        assert!(row.matches_query(&thread_id.to_string()[..8]));
    }

    #[test]
    fn relative_time_formats_zero_seconds_as_now() {
        let reference = DateTime::parse_from_rfc3339("2026-05-02T12:00:00Z")
            .expect("valid timestamp")
            .with_timezone(&Utc);

        assert_eq!(format_relative_time(reference, Some(reference)), "now");
        assert_eq!(
            format_relative_time(reference, Some(reference - Duration::seconds(1))),
            "1s ago"
        );
    }

    #[test]
    fn long_relative_time_uses_words() {
        let reference = DateTime::parse_from_rfc3339("2026-05-02T12:00:00Z")
            .expect("valid timestamp")
            .with_timezone(&Utc);

        assert_eq!(format_relative_time_long(reference, reference), "now");
        assert_eq!(
            format_relative_time_long(reference, reference - Duration::minutes(20)),
            "20 minutes ago"
        );
        assert_eq!(
            format_relative_time_long(reference, reference - Duration::hours(1)),
            "1 hour ago"
        );
    }

    #[test]
    fn expanded_session_details_include_metadata() {
        let thread_id =
            ThreadId::from_string("019dabc1-0ef5-7431-b81c-03037f51f62c").expect("thread id");
        let loader = page_only_loader(|_| {});
        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ true,
            /*filter_cwd*/ None,
            SessionPickerAction::Resume,
        );
        state.clock_format = ClockFormat::TwentyFourHour;
        state.relative_time_reference = parse_timestamp_str("2026-05-02T14:48:19Z");
        let row = Row {
            backend_id: None,
            history_mode: None,
            path: Some(PathBuf::from("/tmp/a.jsonl")),
            preview: String::from("first message"),
            thread_id: Some(thread_id),
            thread_name: Some(String::from("feat(tui): add raw scrollback mode")),
            created_at: parse_timestamp_str("2026-05-02T14:31:08Z"),
            updated_at: parse_timestamp_str("2026-05-02T14:48:19Z"),
            cwd: Some(PathBuf::from("/Users/felipe.coury/code/codex")),
            git_branch: Some(String::from("codex/raw-scrollback-mode")),
        };

        let rendered = render_expanded_session_details(&row, &state, /*width*/ 120)
            .into_iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        let expected_directory =
            format_directory_display(row.cwd.as_deref().expect("cwd"), /*max_width*/ None);

        assert!(rendered.contains(
            "Session:    feat(tui): add raw scrollback mode (019dabc1-0ef5-7431-b81c-03037f51f62c)"
        ));
        assert!(rendered.contains("Created:    17 minutes ago · 2026-05-02 14:31:08"));
        assert!(rendered.contains("Updated:    now · 2026-05-02 14:48:19"));
        assert!(rendered.contains(&format!("Directory:  {expected_directory}")));
        state.cloud_backends.insert(state.backend_id);
        insta::assert_snapshot!(
            render_expanded_session_details(&row, &state, /*width*/ 53)[0].to_string(),
            @"  │ Session:    ☁️ feat(tui): add raw scrollback mod…"
        );
        assert!(rendered.contains("Branch:      codex/raw-scrollback-mode"));
        assert!(rendered.contains("Conversation:"));
    }

    #[test]
    fn footer_prioritizes_active_sort_timestamp() {
        let updated = render_footer_lines(
            ThreadSortKey::UpdatedAt,
            "5h ago",
            "3h ago",
            Some("main"),
            Some("tmp/codex"),
            /*show_cwd*/ true,
            /*width*/ 80,
        );
        let created = render_footer_lines(
            ThreadSortKey::CreatedAt,
            "5h ago",
            "3h ago",
            Some("main"),
            Some("tmp/codex"),
            /*show_cwd*/ true,
            /*width*/ 80,
        );

        assert_eq!(updated.len(), 1);
        assert_eq!(created.len(), 1);
        assert!(updated[0].to_string().starts_with("  3h ago"));
        assert!(created[0].to_string().starts_with("  5h ago"));
        assert!(!updated[0].to_string().contains("created 5h ago"));
        assert!(!created[0].to_string().contains("updated 3h ago"));
        assert_metadata_order(&updated[0], "⌁ tmp/codex", " main");
        assert_metadata_order(&created[0], "⌁ tmp/codex", " main");
    }

    #[test]
    fn footer_marks_missing_branch() {
        let footer = render_footer_lines(
            ThreadSortKey::UpdatedAt,
            "5h ago",
            "3h ago",
            /*branch*/ None,
            Some("/tmp/codex"),
            /*show_cwd*/ true,
            /*width*/ 80,
        );

        assert_eq!(footer.len(), 1);
        let rendered = footer[0].to_string();
        assert!(rendered.contains("⌁ /tmp/codex"));
        assert!(rendered.contains(" no branch"));
        assert_metadata_order(&footer[0], "⌁ /tmp/codex", " no branch");
    }

    #[test]
    fn footer_branch_expands_when_line_has_room() {
        let branch = "etraut/animations-false-improvements";
        let footer = render_footer_lines(
            ThreadSortKey::UpdatedAt,
            "5h ago",
            "4h ago",
            Some(branch),
            Some("~/code/codex.etraut-animations-false-improvements/codex-rs"),
            /*show_cwd*/ true,
            /*width*/ 140,
        );

        assert_eq!(footer.len(), 1);
        assert!(footer[0].to_string().contains(branch));
    }

    #[test]
    fn footer_cwd_truncates_to_responsive_column() {
        let cwd = "~/code/codex.owner-extremely-long-worktree-name-that-needs-truncating/codex-rs";
        let branch = "owner/branch";
        let footer = render_footer_lines(
            ThreadSortKey::UpdatedAt,
            "5h ago",
            "4h ago",
            Some(branch),
            Some(cwd),
            /*show_cwd*/ true,
            /*width*/ 80,
        );

        assert_eq!(footer.len(), 1);
        let footer = footer[0].to_string();
        assert!(!footer.contains(cwd));
        assert!(footer.contains("⌁ ~/code/codex."));
        assert!(footer.contains("..."));
        assert!(footer.contains(" owner/branch"));
    }

    #[test]
    fn footer_omits_cwd_when_hidden() {
        let footer = render_footer_lines(
            ThreadSortKey::UpdatedAt,
            "5h ago",
            "4h ago",
            Some("owner/branch"),
            Some("~/code/codex.owner-worktree/codex-rs"),
            /*show_cwd*/ false,
            /*width*/ 80,
        );

        assert_eq!(footer.len(), 1);
        let footer = footer[0].to_string();
        assert!(footer.contains("4h ago"));
        assert!(footer.contains(" owner/branch"));
        assert!(!footer.contains("⌁"));
        assert!(!footer.contains("~/code"));
    }

    fn assert_metadata_order(line: &Line<'_>, first: &str, second: &str) {
        let rendered = line.to_string();
        let first_index = rendered.find(first).expect("first metadata item");
        let second_index = rendered.find(second).expect("second metadata item");
        assert!(first_index < second_index);
    }

    #[test]
    fn remote_thread_list_params_omit_provider_filter() {
        let params = thread_list_params(
            Some(String::from("cursor-1")),
            Some(ThreadListCwdFilter::One("repo/on/server".to_string())),
            SessionStatus::Active,
            ProviderFilter::Any,
            ThreadSortKey::UpdatedAt,
            /*include_non_interactive*/ false,
            /*use_state_db_only*/ false,
        );

        assert_eq!(params.cursor, Some(String::from("cursor-1")));
        assert_eq!(params.model_providers, None);
        assert_eq!(
            params.source_kinds,
            Some(vec![ThreadSourceKind::Cli, ThreadSourceKind::VsCode])
        );
        assert_eq!(
            params.cwd,
            Some(ThreadListCwdFilter::One(String::from("repo/on/server")))
        );
    }

    #[test]
    fn remote_thread_list_params_can_include_non_interactive_sources() {
        let params = thread_list_params(
            Some(String::from("cursor-1")),
            /*cwd_filter*/ None,
            SessionStatus::Active,
            ProviderFilter::Any,
            ThreadSortKey::UpdatedAt,
            /*include_non_interactive*/ true,
            /*use_state_db_only*/ false,
        );

        assert_eq!(params.cursor, Some(String::from("cursor-1")));
        assert_eq!(params.model_providers, None);
        let source_kinds = crate::resume_source_kinds(/*include_non_interactive*/ true);
        assert_eq!(params.source_kinds, Some(source_kinds));
    }

    #[test]
    fn remote_picker_sends_cwd_filter_without_local_post_filtering() {
        let recorded_requests: Arc<Mutex<Vec<PageLoadRequest>>> = Arc::new(Mutex::new(Vec::new()));
        let request_sink = recorded_requests.clone();
        let loader = page_only_loader(move |req: PageLoadRequest| {
            request_sink.lock().unwrap().push(req);
        });
        let remote_cwd = Some(PathBuf::from("/srv/link-project"));
        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::Any,
            /*show_all*/ false,
            remote_cwd.clone(),
            SessionPickerAction::Resume,
        );
        state.local_filter_cwd =
            local_picker_cwd_filter(&remote_cwd, /*uses_remote_filesystem*/ true);

        state.start_initial_load();

        {
            let guard = recorded_requests.lock().unwrap();
            assert_eq!(guard.len(), 1);
            assert_eq!(guard[0].cwd_filter, remote_cwd);
            assert_eq!(guard[0].mode, PageLoadMode::StoreDefault);
        }

        let row = Row {
            backend_id: None,
            history_mode: None,
            path: None,
            preview: String::from("remote session"),
            thread_id: Some(ThreadId::new()),
            thread_name: None,
            created_at: None,
            updated_at: None,
            cwd: Some(PathBuf::from("/srv/real-project")),
            git_branch: None,
        };

        assert!(state.row_matches_filter(&row));
    }

    #[test]
    fn remote_picker_does_not_filter_rows_by_local_cwd() {
        let loader = page_only_loader(|_| {});
        let state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::Any,
            /*show_all*/ false,
            /*filter_cwd*/ None,
            SessionPickerAction::Resume,
        );
        let row = Row {
            backend_id: None,
            history_mode: None,
            path: None,
            preview: String::from("remote session"),
            thread_id: Some(ThreadId::new()),
            thread_name: None,
            created_at: None,
            updated_at: None,
            cwd: Some(PathBuf::from("/srv/remote-project")),
            git_branch: None,
        };

        assert!(state.row_matches_filter(&row));
    }

    #[test]
    fn mixed_backend_resume_table_snapshot() {
        let loader = page_only_loader(|_| {});
        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ true,
            /*filter_cwd*/ None,
            SessionPickerAction::Resume,
        );

        let now = parse_timestamp_str("2026-04-28T16:30:00Z").expect("timestamp");
        let unread_id = ThreadId::from_u128(/*value*/ 2);
        let mut rows = [
            Row {
                backend_id: None,
                history_mode: None,
                path: Some(PathBuf::from("/tmp/a.jsonl")),
                preview: String::from("Fix resume picker timestamps"),
                thread_id: None,
                thread_name: None,
                created_at: Some(now - Duration::minutes(16)),
                updated_at: Some(now - Duration::seconds(42)),
                cwd: None,
                git_branch: None,
            },
            Row {
                backend_id: None,
                history_mode: None,
                path: Some(PathBuf::from("/tmp/b.jsonl")),
                preview: String::from("Investigate lazy pagination cap"),
                thread_id: Some(unread_id),
                thread_name: None,
                created_at: Some(now - Duration::hours(1)),
                updated_at: Some(now - Duration::minutes(35)),
                cwd: None,
                git_branch: None,
            },
            Row {
                backend_id: None,
                history_mode: None,
                path: Some(PathBuf::from("/tmp/c.jsonl")),
                preview: String::from("Explain the codebase"),
                thread_id: None,
                thread_name: None,
                created_at: Some(now - Duration::hours(2)),
                updated_at: Some(now - Duration::hours(2)),
                cwd: None,
                git_branch: None,
            },
        ];
        let local_backend = state.backend_id;
        let cloud_backend = crate::backend_id::BackendId::new();
        state.cloud_backends.insert(cloud_backend);
        rows[0].backend_id = Some(cloud_backend);
        for row in &mut rows[1..] {
            row.backend_id = Some(local_backend);
        }
        let mut local_page = page(
            rows[1..].to_vec(),
            /*next_cursor*/ None,
            /*num_scanned_files*/ 2,
            /*reached_scan_cap*/ false,
        );
        local_page.read_states.insert(
            unread_id.to_string(),
            codex_app_server_protocol::ThreadReadState {
                first_unread: Some(codex_app_server_protocol::ThreadUnreadPosition::ThreadStart),
                revision: "revision".into(),
            },
        );
        state.ingest_page(local_page);
        state.selected = 0;
        state.ingest_page(page(
            vec![rows[0].clone()],
            /*next_cursor*/ None,
            /*num_scanned_files*/ 1,
            /*reached_scan_cap*/ false,
        ));
        state.relative_time_reference = Some(now);
        state.scroll_top = 0;
        state.update_viewport(/*rows*/ 12, /*width*/ 80);

        assert_eq!(
            state
                .filtered_rows
                .iter()
                .map(|row| row.backend_id)
                .collect::<Vec<_>>(),
            vec![
                Some(cloud_backend),
                Some(local_backend),
                Some(local_backend)
            ]
        );
        assert_eq!(state.selected, 1);

        let snapshot = render_picker_list(&state, /*width*/ 80, /*height*/ 12);
        assert_snapshot!("resume_picker_table", snapshot);
        let cloud_row = &state.filtered_rows[0];
        insta::assert_snapshot!(
            render_dense_session_lines(
                cloud_row,
                &state,
                /*is_selected*/ false,
                /*is_expanded*/ false,
                /*is_zebra*/ false,
                /*width*/ 30,
            )[0]
                .to_string()
                .trim_end(),
            @"  42s ago     ☁️ Fix resume …"
        );
    }

    #[test]
    fn resume_search_error_snapshot() {
        use crate::custom_terminal::Terminal;
        use crate::test_backend::VT100Backend;

        let loader = page_only_loader(|_| {});
        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ true,
            /*filter_cwd*/ None,
            SessionPickerAction::Resume,
        );
        state.inline_error = Some(String::from(
            "Failed to read session metadata from /tmp/missing.jsonl",
        ));

        let width: u16 = 80;
        let height: u16 = 1;
        let backend = VT100Backend::new(width, height);
        let mut terminal = Terminal::with_options(backend).expect("terminal");
        terminal.set_viewport_area(Rect::new(0, 0, width, height));

        {
            let mut frame = terminal.get_frame();
            let line = search_line(&state, frame.area().width);
            frame.render_widget_ref(&line, frame.area());
        }
        terminal.flush().expect("flush");

        let snapshot = terminal.backend().to_string();
        assert_snapshot!("resume_picker_search_error", snapshot);

        #[cfg(unix)]
        {
            state.inline_error = Some(crate::tui::EventBroker::SUSPEND_TIMEOUT_MESSAGE.into());
            let mut frame = terminal.get_frame();
            let line = search_line(&state, frame.area().width);
            frame.render_widget_ref(&line, frame.area());
            terminal.flush().expect("flush");
            assert_snapshot!(terminal.backend().to_string(), @"Press Ctrl+Z to retry. Timed out waiting for terminal color reports.");
        }
    }

    #[test]
    fn hint_line_switches_esc_label_for_search_mode() {
        let loader = page_only_loader(|_| {});
        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ true,
            /*filter_cwd*/ None,
            SessionPickerAction::Resume,
        );

        assert!(footer_lines_text(&state, /*width*/ 220).contains("esc start new"));

        state.query = String::from("picker");

        assert!(footer_lines_text(&state, /*width*/ 220).contains("esc clear search"));
    }

    #[test]
    fn hint_line_labels_cancel_keys_as_exit_for_existing_session_resume_picker() {
        let loader = page_only_loader(|_| {});
        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ true,
            /*filter_cwd*/ None,
            SessionPickerAction::Resume,
        );
        state.launch_context = SessionPickerLaunchContext::ExistingSession {
            current_thread_id: None,
        };

        let wide = footer_lines_text(&state, /*width*/ 220);
        assert!(wide.contains("esc exit"));
        assert!(wide.contains("⌃c exit"));

        let compact = footer_lines_text(&state, /*width*/ 119);
        assert!(compact.contains("esc exit"));
        assert!(compact.contains("⌃c exit"));

        state.query = String::from("picker");

        assert!(footer_lines_text(&state, /*width*/ 220).contains("esc clear search"));
    }

    #[test]
    fn hint_line_switches_density_label() {
        let loader = page_only_loader(|_| {});
        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ true,
            /*filter_cwd*/ None,
            SessionPickerAction::Resume,
        );

        assert!(footer_lines_text(&state, /*width*/ 220).contains("⌃o dense view"));
        assert!(footer_lines_text(&state, /*width*/ 220).contains("⌃t transcript"));
        assert!(footer_lines_text(&state, /*width*/ 220).contains("⌃e expand"));
        state.keymap.list.move_left = vec![crate::key_hint::ctrl(KeyCode::Char('h'))];
        state.keymap.list.move_right = vec![crate::key_hint::ctrl(KeyCode::Char('l'))];
        let remapped_footer = footer_lines_text(&state, /*width*/ 220);
        assert!(
            remapped_footer.contains("⌃h/⌃l change option"),
            "{remapped_footer}"
        );
        state.keymap.list.move_left.clear();
        state.keymap.list.move_right.clear();
        assert!(!footer_lines_text(&state, /*width*/ 220).contains("change option"));

        state.density = SessionListDensity::Dense;

        assert!(footer_lines_text(&state, /*width*/ 220).contains("⌃o comfortable view"));
    }

    #[test]
    fn hint_line_compacts_on_narrow_width() {
        let loader = page_only_loader(|_| {});
        let state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ true,
            /*filter_cwd*/ None,
            SessionPickerAction::Resume,
        );

        let rendered = footer_lines_text(&state, /*width*/ 119);

        assert!(rendered.contains("esc new"));
        assert!(rendered.contains("tab focus"));
        assert!(rendered.contains("←/→ option"));
        assert!(rendered.contains("⌃o dense"));
        assert!(rendered.contains("⌃t preview"));
        assert!(rendered.contains("⌃e exp"));
        assert!(!rendered.contains("focus sort/filter"));
    }

    #[test]
    fn hint_line_snapshot_uses_distributed_wide_footer() {
        let loader = page_only_loader(|_| {});
        let state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ true,
            /*filter_cwd*/ None,
            SessionPickerAction::Resume,
        );

        assert_snapshot!(
            "resume_picker_footer_wide",
            footer_snapshot(&state, /*width*/ 220, /*list_height*/ 20)
        );
    }

    #[test]
    fn hint_line_snapshot_uses_compact_footer() {
        let loader = page_only_loader(|_| {});
        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ true,
            /*filter_cwd*/ None,
            SessionPickerAction::Resume,
        );
        state.query = String::from("picker");
        state.density = SessionListDensity::Dense;

        assert_snapshot!(
            "resume_picker_footer_compact",
            footer_snapshot(&state, /*width*/ 96, /*list_height*/ 20)
        );
    }

    #[test]
    fn hint_line_preserves_primary_action_labels_when_very_narrow() {
        let loader = page_only_loader(|_| {});
        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ true,
            /*filter_cwd*/ None,
            SessionPickerAction::Resume,
        );
        state.density = SessionListDensity::Dense;

        let width = 38;
        let lines = footer_hint_lines(&state, width);
        let rendered = lines
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");

        assert!(lines.iter().all(|line| line.width() <= width as usize));
        assert_eq!(
            rendered,
            " enter resume   esc new   ⌃c quit\n ⌃o comfy   ⌃t preview   ↑/↓ browse"
        );
    }

    #[test]
    fn hint_line_shows_loading_transcript_mode() {
        let loader = page_only_loader(|_| {});
        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ true,
            /*filter_cwd*/ None,
            SessionPickerAction::Resume,
        );
        state.pending_transcript_open = Some((state.backend_id, ThreadId::new()));

        let rendered = footer_lines_text(&state, /*width*/ 80);

        assert!(rendered.contains("loading transcript"));
        assert!(rendered.contains("⌃c quit"));
        assert!(!rendered.contains("enter"));
    }

    #[test]
    fn picker_footer_percent_reports_scroll_progress() {
        let loader = page_only_loader(|_| {});
        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ true,
            /*filter_cwd*/ None,
            SessionPickerAction::Resume,
        );
        state.filtered_rows = (0..10)
            .map(|idx| {
                make_row(
                    &format!("/tmp/{idx}.jsonl"),
                    "2026-05-02T12:00:00Z",
                    &format!("row {idx}"),
                )
            })
            .collect();

        state.scroll_top = 0;
        assert_eq!(picker_footer_percent(&state, /*list_height*/ 6), 0);

        state.scroll_top = state.filtered_rows.len() - 1;
        assert_eq!(picker_footer_percent(&state, /*list_height*/ 6), 100);
    }

    #[test]
    fn picker_footer_progress_label_shows_position_total_and_percent() {
        let loader = page_only_loader(|_| {});
        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ true,
            /*filter_cwd*/ None,
            SessionPickerAction::Resume,
        );
        state.filtered_rows = (0..10)
            .map(|idx| {
                make_row(
                    &format!("/tmp/{idx}.jsonl"),
                    "2026-05-02T12:00:00Z",
                    &format!("row {idx}"),
                )
            })
            .collect();
        state.selected = 2;

        let label = picker_footer_progress_label(&state, /*list_height*/ 6, /*width*/ 80);

        assert_eq!(label, " 3 / 10 · 0% ");
        assert!(!label.contains('-'));
    }

    #[test]
    fn picker_footer_progress_label_uses_known_count_when_more_pages_exist() {
        let loader = page_only_loader(|_| {});
        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ true,
            /*filter_cwd*/ None,
            SessionPickerAction::Resume,
        );
        state.filtered_rows = (0..10)
            .map(|idx| {
                make_row(
                    &format!("/tmp/{idx}.jsonl"),
                    "2026-05-02T12:00:00Z",
                    &format!("row {idx}"),
                )
            })
            .collect();
        state.selected = 2;
        state.pagination.next_cursor = Some(PageCursor::AppServer(String::from("cursor-1")));

        let label = picker_footer_progress_label(&state, /*list_height*/ 6, /*width*/ 80);

        assert_eq!(label, " 3 / 10 · 0% ");
    }

    #[test]
    fn picker_footer_progress_label_freezes_percent_while_loading() {
        let loader = page_only_loader(|_| {});
        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ true,
            /*filter_cwd*/ None,
            SessionPickerAction::Resume,
        );
        state.filtered_rows = (0..10)
            .map(|idx| {
                make_row(
                    &format!("/tmp/{idx}.jsonl"),
                    "2026-05-02T12:00:00Z",
                    &format!("row {idx}"),
                )
            })
            .collect();
        state.selected = 9;
        state.scroll_top = 9;
        state.pagination.next_cursor = Some(PageCursor::AppServer(String::from("cursor-1")));
        state.pagination.start_load(
            /*request_token*/ 1,
            /*search_token*/ None,
            PageLoadMode::StoreDefault,
        );
        state.frozen_footer_percent = Some(37);

        let label = picker_footer_progress_label(&state, /*list_height*/ 6, /*width*/ 80);

        assert_eq!(label, " 10 / 10… · 37% ");
    }

    #[test]
    fn picker_footer_percent_is_complete_when_not_scrollable() {
        let loader = page_only_loader(|_| {});
        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ true,
            /*filter_cwd*/ None,
            SessionPickerAction::Resume,
        );

        assert_eq!(picker_footer_percent(&state, /*list_height*/ 20), 100);

        state.filtered_rows = vec![make_row(
            "/tmp/1.jsonl",
            "2026-05-02T12:00:00Z",
            "single row",
        )];
        assert_eq!(picker_footer_percent(&state, /*list_height*/ 20), 100);
    }

    #[tokio::test]
    async fn ctrl_o_toggles_density_without_typing_into_search() {
        let loader = page_only_loader(|_| {});
        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ true,
            /*filter_cwd*/ None,
            SessionPickerAction::Resume,
        );
        state.query = String::from("pick");

        state
            .handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL))
            .await
            .unwrap();

        assert_eq!(state.density, SessionListDensity::Dense);
        assert_eq!(state.query, "pick");
    }

    #[tokio::test]
    async fn ctrl_t_requests_selected_session_transcript() {
        let thread_id = ThreadId::new();
        let recorded_requests: Arc<Mutex<Vec<ThreadId>>> = Arc::new(Mutex::new(Vec::new()));
        let request_sink = recorded_requests.clone();
        let loader: PickerLoader = Arc::new(move |request| {
            if let PickerLoadRequest::Transcript { thread_id, .. } = request {
                request_sink.lock().unwrap().push(thread_id);
            }
        });
        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ true,
            /*filter_cwd*/ None,
            SessionPickerAction::Resume,
        );
        state.filtered_rows = vec![Row {
            backend_id: None,
            history_mode: None,
            path: None,
            preview: String::from("preview"),
            thread_id: Some(thread_id),
            thread_name: None,
            created_at: None,
            updated_at: None,
            cwd: None,
            git_branch: None,
        }];

        state
            .handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL))
            .await
            .unwrap();

        assert_eq!(state.density, SessionListDensity::Comfortable);
        assert_eq!(*recorded_requests.lock().unwrap(), vec![thread_id]);
        let key = (state.backend_id, thread_id);
        assert_eq!(state.pending_transcript_open, Some(key));
        assert!(matches!(
            state.transcript_cells.get(&key),
            Some(SessionTranscriptState::Loading)
        ));
    }

    #[tokio::test]
    async fn transcript_loading_consumes_picker_input() {
        let loader = page_only_loader(|_| {});
        let thread_id = ThreadId::new();
        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ true,
            /*filter_cwd*/ None,
            SessionPickerAction::Resume,
        );
        state.filtered_rows = vec![
            Row {
                backend_id: None,
                history_mode: None,
                path: None,
                preview: String::from("one"),
                thread_id: Some(ThreadId::new()),
                thread_name: None,
                created_at: None,
                updated_at: None,
                cwd: None,
                git_branch: None,
            },
            Row {
                backend_id: None,
                history_mode: None,
                path: None,
                preview: String::from("two"),
                thread_id: Some(ThreadId::new()),
                thread_name: None,
                created_at: None,
                updated_at: None,
                cwd: None,
                git_branch: None,
            },
        ];
        state.pending_transcript_open = Some((state.backend_id, thread_id));

        let selection = state
            .handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE))
            .await
            .unwrap();

        assert!(selection.is_none());
        assert_eq!(state.selected, 0);
        assert_eq!(state.query, "");

        let selection = state
            .handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE))
            .await
            .unwrap();

        assert!(selection.is_none());
        assert_eq!(state.query, "");
    }

    #[tokio::test]
    async fn escape_cancels_transcript_loading_and_restores_picker_navigation() {
        let thread_id = ThreadId::new();
        let cancellation = Arc::new(Mutex::new(None));
        let cancellation_sink = cancellation.clone();
        let loader: PickerLoader = Arc::new(move |request| {
            if let PickerLoadRequest::Transcript { cancellation, .. } = request {
                *cancellation_sink.lock().unwrap() = Some(cancellation);
            }
        });
        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ true,
            /*filter_cwd*/ None,
            SessionPickerAction::Resume,
        );
        let mut first = make_row("/tmp/1.jsonl", "2026-05-02T12:00:00Z", "one");
        first.thread_id = Some(thread_id);
        state.filtered_rows = vec![
            first,
            make_row("/tmp/2.jsonl", "2026-05-02T12:00:00Z", "two"),
        ];

        state
            .handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL))
            .await
            .unwrap();
        let key = (state.backend_id, thread_id);
        assert_eq!(state.pending_transcript_open, Some(key));

        state
            .handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
            .await
            .unwrap();

        assert_eq!(state.pending_transcript_open, None);
        assert!(!state.transcript_cells.contains_key(&key));
        assert!(
            cancellation
                .lock()
                .unwrap()
                .as_mut()
                .expect("transcript cancellation receiver")
                .try_recv()
                .is_ok()
        );

        state
            .handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE))
            .await
            .unwrap();
        assert_eq!(state.selected, 1);
    }

    #[tokio::test]
    async fn transcript_loading_still_allows_ctrl_c_exit() {
        let loader = page_only_loader(|_| {});
        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ true,
            /*filter_cwd*/ None,
            SessionPickerAction::Resume,
        );
        state.pending_transcript_open = Some((state.backend_id, ThreadId::new()));

        let selection = state
            .handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL))
            .await
            .unwrap();

        assert!(matches!(selection, Some(SessionSelection::Exit)));
    }

    #[test]
    fn transcript_loading_overlay_snapshot() {
        use crate::custom_terminal::Terminal;
        use crate::test_backend::VT100Backend;

        let loader = page_only_loader(|_| {});
        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ true,
            /*filter_cwd*/ None,
            SessionPickerAction::Resume,
        );
        let thread_id = ThreadId::new();
        state.pending_transcript_open = Some((state.backend_id, thread_id));
        state.filtered_rows = vec![
            Row {
                backend_id: None,
                history_mode: None,
                path: None,
                preview: String::from("Find pending threads and emails"),
                thread_id: Some(thread_id),
                thread_name: None,
                created_at: None,
                updated_at: None,
                cwd: None,
                git_branch: None,
            },
            Row {
                backend_id: None,
                history_mode: None,
                path: None,
                preview: String::from("Plan raw scrollback mode"),
                thread_id: Some(ThreadId::new()),
                thread_name: None,
                created_at: None,
                updated_at: None,
                cwd: None,
                git_branch: None,
            },
        ];
        state.update_viewport(/*rows*/ 7, /*width*/ 80);

        let width: u16 = 80;
        let height: u16 = 7;
        let backend = VT100Backend::new(width, height);
        let mut terminal = Terminal::with_options(backend).expect("terminal");
        terminal.set_viewport_area(Rect::new(0, 0, width, height));

        {
            let mut frame = terminal.get_frame();
            let area = frame.area();
            render_list(&mut frame, area, &state);
            render_transcript_loading_overlay(&mut frame, area);
        }
        terminal.flush().expect("flush");

        let snapshot = terminal
            .backend()
            .to_string()
            .lines()
            .map(str::trim_end)
            .collect::<Vec<_>>()
            .join("\n");
        assert_snapshot!("resume_picker_transcript_loading_overlay", snapshot);
    }

    #[tokio::test]
    async fn raw_ctrl_t_requests_selected_session_transcript() {
        let thread_id = ThreadId::new();
        let recorded_requests: Arc<Mutex<Vec<ThreadId>>> = Arc::new(Mutex::new(Vec::new()));
        let request_sink = recorded_requests.clone();
        let loader: PickerLoader = Arc::new(move |request| {
            if let PickerLoadRequest::Transcript { thread_id, .. } = request {
                request_sink.lock().unwrap().push(thread_id);
            }
        });
        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ true,
            /*filter_cwd*/ None,
            SessionPickerAction::Resume,
        );
        state.filtered_rows = vec![Row {
            backend_id: None,
            history_mode: None,
            path: None,
            preview: String::from("preview"),
            thread_id: Some(thread_id),
            thread_name: None,
            created_at: None,
            updated_at: None,
            cwd: None,
            git_branch: None,
        }];

        state
            .handle_key(KeyEvent::new(KeyCode::Char('\u{0014}'), KeyModifiers::NONE))
            .await
            .unwrap();

        assert_eq!(*recorded_requests.lock().unwrap(), vec![thread_id]);
    }

    #[tokio::test]
    async fn ctrl_t_on_row_without_thread_id_shows_inline_error() {
        let loader = page_only_loader(|_| {});
        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ true,
            /*filter_cwd*/ None,
            SessionPickerAction::Resume,
        );
        state.filtered_rows = vec![Row {
            backend_id: None,
            history_mode: None,
            path: Some(PathBuf::from("/tmp/a.jsonl")),
            preview: String::from("preview"),
            thread_id: None,
            thread_name: None,
            created_at: None,
            updated_at: None,
            cwd: None,
            git_branch: None,
        }];

        state
            .handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL))
            .await
            .unwrap();

        assert_eq!(
            state.inline_error.as_deref(),
            Some("No transcript available for this session")
        );
    }

    #[tokio::test]
    async fn loaded_transcript_waits_for_loading_frame_before_opening_overlay() {
        let thread_id = ThreadId::new();
        let (tx, mut receipts) = tokio::sync::mpsc::unbounded_channel();
        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            Arc::new(move |request| tx.send(request).unwrap()),
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ true,
            /*filter_cwd*/ None,
            SessionPickerAction::Resume,
        );
        state.keymap = RuntimeKeymap::from_config(
            &serde_json::from_value(serde_json::json!({
                "pager": {"scroll_up": ["ctrl-space x", "ctrl-x ctrl-space"]},
                "editor": {"move_line_start": ["alt-a", "ctrl-x h"]}
            }))
            .unwrap(),
        )
        .unwrap();
        let owner = BackendId::new();
        let key = (owner, thread_id);
        state.pending_transcript_open = Some(key);
        state.bidi_layout = true;
        let cells: TranscriptCells = vec![Arc::new(crate::history_cell::new_user_prompt(
            "transcript שלום".into(),
            vec![],
            vec![],
            vec![],
        ))];

        state
            .transcript_cells
            .insert(key, SessionTranscriptState::Loading);
        state
            .handle_background_event(BackgroundEvent::Transcript {
                backend_id: owner,
                thread_id,
                transcript: Ok(LoadedTranscript {
                    cells,
                    unread_revision: Some("observed".into()),
                }),
            })
            .await
            .unwrap();

        assert!(state.overlay.is_none());
        assert_eq!(state.pending_transcript_open, Some(key));
        assert!(matches!(
            state.transcript_cells.get(&key),
            Some(SessionTranscriptState::Loaded(..))
        ));

        assert!(state.note_transcript_loading_frame_drawn());
        state.open_pending_transcript_if_ready();

        assert!(matches!(state.overlay, Some(Overlay::Transcript(_))));
        assert_eq!(state.pending_transcript_open, None);
        let select = KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL);
        assert_eq!(state.route_key_chord(select), Some(select));
        assert_eq!(
            state.route_key_chord(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL)),
            None
        );
        assert!(state.chord_matcher.is_pending());
        tokio::time::pause();
        tokio::time::advance(crate::keymap::CHORD_REVEAL_DELAY).await;
        let mut tui = crate::tui::test_support::make_test_tui().expect("tui");
        assert!(receipts.try_recv().is_err());
        tui.defer_screen_size(Size::new(80, 24));
        tui.screen_size_for_event(&TuiEvent::Draw).unwrap();
        state
            .handle_overlay_event(&mut tui, TuiEvent::Draw)
            .unwrap();
        assert!(
            matches!(receipts.try_recv(), Ok(PickerLoadRequest::Acknowledge { backend_id, thread_id: id, revision })
            if backend_id == owner && id == thread_id && revision == "observed")
        );
        assert!(tui.shortcut_hud_area.is_some());
        let (requester, mut frames) = FrameRequester::test_channel();
        state.requester = requester;
        assert_eq!(state.route_key_chord(select), Some(select));
        assert!(!state.chord_matcher.is_pending());
        frames
            .try_recv()
            .expect("redraw after a transcript key clears the guide");
        state
            .handle_overlay_event(
                &mut tui,
                TuiEvent::Key(KeyEvent::new(KeyCode::F(3), KeyModifiers::NONE)),
            )
            .unwrap();
        state
            .handle_overlay_event(&mut tui, TuiEvent::Paste("tail".into()))
            .unwrap();
        for (keys, insertion) in [
            (
                vec![KeyEvent::new(KeyCode::Char('a'), KeyModifiers::ALT)],
                "A",
            ),
            (
                vec![
                    KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL),
                    KeyEvent::new(KeyCode::Char('h'), KeyModifiers::NONE),
                ],
                "B",
            ),
        ] {
            for key in keys {
                if let Some(key) = state.route_key_chord(key) {
                    state
                        .handle_overlay_event(&mut tui, TuiEvent::Key(key))
                        .unwrap();
                }
            }
            state
                .handle_overlay_event(&mut tui, TuiEvent::Paste(insertion.into()))
                .unwrap();
        }
        let area = Rect::new(
            /*x*/ 0, /*y*/ 0, /*width*/ 80, /*height*/ 12,
        );
        let mut buffer = ratatui::buffer::Buffer::empty(area);
        let Some(Overlay::Transcript(overlay)) = &mut state.overlay else {
            panic!("transcript preview");
        };
        overlay.render(area, &mut buffer);
        let text = buffer
            .content()
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect::<String>();
        assert!(text.contains("transcript םולש"), "{text}");
        assert!(text.contains("BAtail"), "Find query: {text}");

        state.overlay = None;
        state.keymap = RuntimeKeymap::from_config(
            &serde_json::from_value(serde_json::json!({"list": {"page_up": "leader p"}})).unwrap(),
        )
        .unwrap();
        for completion in [KeyCode::Char('p'), KeyCode::F(12)] {
            assert_eq!(
                state.route_key_chord(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL)),
                None
            );
            while frames.try_recv().is_ok() {}
            let _ = state.route_key_chord(KeyEvent::new(completion, KeyModifiers::NONE));
            assert!(!state.chord_matcher.is_pending());
            frames
                .try_recv()
                .expect("redraw even when the routed key has no effect");
        }
    }

    #[tokio::test]
    async fn linked_transcript_handoff_restores_mouse_capture() {
        use crate::tui::MouseCapture;

        for outcome in ["canceled", "failed", "loaded"] {
            let mut state = PickerState::new(
                BackendId::new(),
                FrameRequester::test_dummy(),
                page_only_loader(|_| {}),
                ProviderFilter::MatchDefault(String::from("openai")),
                /*show_all*/ true,
                /*filter_cwd*/ None,
                SessionPickerAction::Resume,
            );
            let thread_id = ThreadId::new();
            let key = (state.backend_id, thread_id);
            state.overlay = Some(Overlay::new_transcript(
                Vec::new(),
                state.keymap.pager.clone(),
                state.copy_on_select,
                state.mouse_scroll_speed,
                state.bidi_layout,
            ));
            let mut tui = crate::tui::test_support::make_test_tui().expect("tui");
            state
                .handle_overlay_event(&mut tui, TuiEvent::Draw)
                .unwrap();
            assert_eq!(tui.mouse_capture, MouseCapture::Enabled);
            let Some(Overlay::Transcript(transcript)) = &mut state.overlay else {
                panic!("transcript preview");
            };
            transcript.pending_thread_link = Some(thread_id);
            state
                .handle_overlay_event(&mut tui, TuiEvent::Draw)
                .unwrap();
            assert_eq!(state.pending_transcript_open, Some(key));
            assert_eq!(tui.mouse_capture, MouseCapture::Inherit);

            if outcome == "canceled" {
                state
                    .handle_transcript_loading_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
            } else {
                let transcript = if outcome == "failed" {
                    Err(std::io::Error::other("failed"))
                } else {
                    Ok(LoadedTranscript {
                        cells: Vec::new(),
                        unread_revision: None,
                    })
                };
                state
                    .handle_background_event(BackgroundEvent::Transcript {
                        backend_id: key.0,
                        thread_id,
                        transcript,
                    })
                    .await
                    .unwrap();
            }
            assert_eq!(tui.mouse_capture, MouseCapture::Inherit);
            if outcome == "loaded" {
                assert!(state.note_transcript_loading_frame_drawn());
                state.open_pending_transcript_if_ready();
                state
                    .handle_overlay_event(&mut tui, TuiEvent::Draw)
                    .unwrap();
                assert_eq!(tui.mouse_capture, MouseCapture::Enabled);
            } else {
                assert!(state.overlay.is_none());
                assert_eq!(state.pending_transcript_open, None);
            }
        }
    }

    #[tokio::test]
    async fn cached_transcript_still_shows_loading_frame_before_opening_overlay() {
        use crate::history_cell::PlainHistoryCell;

        let thread_id = ThreadId::new();
        let loader = page_only_loader(|_| {});
        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ true,
            /*filter_cwd*/ None,
            SessionPickerAction::Resume,
        );
        state.filtered_rows = vec![Row {
            backend_id: None,
            history_mode: None,
            path: None,
            preview: String::from("preview"),
            thread_id: Some(thread_id),
            thread_name: None,
            created_at: None,
            updated_at: None,
            cwd: None,
            git_branch: None,
        }];
        let key = (state.backend_id, thread_id);
        state.transcript_cells.insert(
            key,
            SessionTranscriptState::Loaded(LoadedTranscript {
                cells: vec![Arc::new(PlainHistoryCell::new(vec!["transcript".into()]))],
                unread_revision: None,
            }),
        );

        state
            .handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL))
            .await
            .unwrap();

        assert!(state.overlay.is_none());
        assert_eq!(state.pending_transcript_open, Some(key));

        assert!(state.note_transcript_loading_frame_drawn());
        state.open_pending_transcript_if_ready();

        assert!(matches!(state.overlay, Some(Overlay::Transcript(_))));
        assert_eq!(state.pending_transcript_open, None);
    }

    #[tokio::test]
    async fn ctrl_o_persists_density_preference() {
        let tmp = tempdir().expect("tmpdir");
        let loader = page_only_loader(|_| {});
        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ true,
            /*filter_cwd*/ None,
            SessionPickerAction::Resume,
        );
        state.view_persistence = Some(SessionPickerViewPersistence {
            codex_home: tmp.path().to_path_buf(),
        });

        state
            .handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL))
            .await
            .unwrap();

        assert_eq!(state.density, SessionListDensity::Dense);
        let contents =
            std::fs::read_to_string(tmp.path().join(CONFIG_TOML_FILE)).expect("read config");
        assert_eq!(
            contents,
            r#"[tui]
session_picker_view = "dense"
"#
        );
    }

    #[tokio::test]
    async fn ctrl_o_keeps_toggled_density_when_persistence_fails() {
        let tmp = tempdir().expect("tmpdir");
        let codex_home_file = tmp.path().join("codex-home-file");
        std::fs::write(&codex_home_file, "not a directory").expect("write codex home file");
        let loader = page_only_loader(|_| {});
        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ true,
            /*filter_cwd*/ None,
            SessionPickerAction::Resume,
        );
        state.view_persistence = Some(SessionPickerViewPersistence {
            codex_home: codex_home_file,
        });

        state
            .handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL))
            .await
            .unwrap();

        assert_eq!(state.density, SessionListDensity::Dense);
        assert!(
            state
                .inline_error
                .as_deref()
                .is_some_and(|error| error.contains("Failed to save view mode")),
            "expected persistence error, got {:?}",
            state.inline_error
        );
    }

    #[tokio::test]
    async fn raw_ctrl_o_toggles_density_without_typing_into_search() {
        let loader = page_only_loader(|_| {});
        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ true,
            /*filter_cwd*/ None,
            SessionPickerAction::Resume,
        );
        state.query = String::from("pick");

        state
            .handle_key(KeyEvent::new(KeyCode::Char('\u{000f}'), KeyModifiers::NONE))
            .await
            .unwrap();

        assert_eq!(state.density, SessionListDensity::Dense);
        assert_eq!(state.query, "pick");
    }

    #[tokio::test]
    async fn space_appends_to_search_query() {
        let loader = page_only_loader(|_| {});
        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ true,
            /*filter_cwd*/ None,
            SessionPickerAction::Resume,
        );
        state.query = String::from("resize");

        state
            .handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE))
            .await
            .unwrap();
        state
            .handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE))
            .await
            .unwrap();

        assert_eq!(state.query, "resize r");
        assert_eq!(state.expanded_thread_id, None);
    }

    #[tokio::test]
    async fn ctrl_e_toggles_selected_session_expansion() {
        let thread_id = ThreadId::new();
        let recorded_requests: Arc<Mutex<Vec<ThreadId>>> = Arc::new(Mutex::new(Vec::new()));
        let request_sink = recorded_requests.clone();
        let loader: PickerLoader = Arc::new(move |request| {
            if let PickerLoadRequest::Preview { thread_id, .. } = request {
                request_sink.lock().unwrap().push(thread_id);
            }
        });
        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ true,
            /*filter_cwd*/ None,
            SessionPickerAction::Resume,
        );
        state.filtered_rows = vec![Row {
            backend_id: None,
            history_mode: None,
            path: None,
            preview: String::from("preview"),
            thread_id: Some(thread_id),
            thread_name: None,
            created_at: None,
            updated_at: None,
            cwd: None,
            git_branch: None,
        }];

        state
            .handle_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL))
            .await
            .unwrap();

        assert_eq!(
            state.expanded_thread_id,
            Some((state.backend_id, thread_id))
        );
        assert_eq!(*recorded_requests.lock().unwrap(), vec![thread_id]);

        state
            .handle_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL))
            .await
            .unwrap();

        assert_eq!(state.expanded_thread_id, None);
    }

    #[tokio::test]
    async fn raw_ctrl_e_toggles_selected_session_expansion() {
        let thread_id = ThreadId::new();
        let loader = page_only_loader(|_| {});
        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ true,
            /*filter_cwd*/ None,
            SessionPickerAction::Resume,
        );
        state.filtered_rows = vec![Row {
            backend_id: None,
            history_mode: None,
            path: None,
            preview: String::from("preview"),
            thread_id: Some(thread_id),
            thread_name: None,
            created_at: None,
            updated_at: None,
            cwd: None,
            git_branch: None,
        }];

        state
            .handle_key(KeyEvent::new(KeyCode::Char('\u{0005}'), KeyModifiers::NONE))
            .await
            .unwrap();

        assert_eq!(
            state.expanded_thread_id,
            Some((state.backend_id, thread_id))
        );
    }

    #[test]
    fn toolbar_renders_sort_and_filter_tabs() {
        use crate::custom_terminal::Terminal;
        use crate::test_backend::VT100Backend;

        let loader = page_only_loader(|_| {});
        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ false,
            Some(PathBuf::from("/tmp/project")),
            SessionPickerAction::Resume,
        );
        state.set_repo_filter_available(/*available*/ true);

        let width: u16 = 100;
        let backend = VT100Backend::new(width, /*height*/ 1);
        let mut terminal = Terminal::with_options(backend).expect("terminal");
        terminal.set_viewport_area(Rect::new(0, 0, width, 1));

        {
            let mut frame = terminal.get_frame();
            let line = toolbar_for_width(&state, frame.area().width);
            frame.render_widget_ref(&line, frame.area());
        }
        terminal.flush().expect("flush");

        assert_snapshot!(
            "resume_picker_search_line_sort_filter_tabs",
            terminal.backend().to_string()
        );
    }

    #[test]
    fn toolbar_compacts_on_narrow_width() {
        let loader = page_only_loader(|_| {});
        let state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ false,
            Some(PathBuf::from("/tmp/project")),
            SessionPickerAction::Resume,
        );

        let line = toolbar_for_width(&state, /*width*/ 40).to_string();

        assert!(line.contains("Filter: Cwd "));
        assert!(line.contains(" Active "));
        assert!(line.contains("Sort: Updated "));
        assert!(line.find("Filter: Cwd ") < line.find("Sort: Updated "));
    }

    fn dense_snapshot_row() -> Row {
        Row {
            backend_id: None,
            history_mode: None,
            path: Some(PathBuf::from("/tmp/a.jsonl")),
            preview: String::from(
                "Propose session picker redesign with enough title text to exercise truncation",
            ),
            thread_id: Some(
                ThreadId::from_string("019dabc1-0ef5-7431-b81c-03037f51f62c").expect("thread id"),
            ),
            thread_name: None,
            created_at: parse_timestamp_str("2026-04-28T16:30:00Z"),
            updated_at: parse_timestamp_str("2026-04-28T17:45:00Z"),
            cwd: Some(PathBuf::from(
                "/Users/felipe.coury/code/codex.fcoury-session-picker/codex-rs",
            )),
            git_branch: Some(String::from("fcoury/session-picker")),
        }
    }

    fn render_dense_row_snapshot(
        show_all: bool,
        filter_cwd: Option<PathBuf>,
        width: u16,
    ) -> String {
        use crate::custom_terminal::Terminal;
        use crate::test_backend::VT100Backend;

        let loader = page_only_loader(|_| {});
        let row = dense_snapshot_row();
        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            show_all,
            filter_cwd,
            SessionPickerAction::Resume,
        );
        state.density = SessionListDensity::Dense;
        state.all_rows = vec![row.clone()];
        state.filtered_rows = vec![row];
        state.relative_time_reference =
            Some(parse_timestamp_str("2026-04-28T18:00:00Z").expect("timestamp"));

        let backend = VT100Backend::new(width, /*height*/ 3);
        let mut terminal = Terminal::with_options(backend).expect("terminal");
        terminal.set_viewport_area(Rect::new(0, 0, width, 3));

        {
            let mut frame = terminal.get_frame();
            let area = frame.area();
            render_list(&mut frame, area, &state);
        }
        terminal.flush().expect("flush");

        terminal.backend().to_string()
    }

    #[test]
    fn dense_session_snapshot_omits_cwd_in_cwd_filter() {
        assert_snapshot!(
            "resume_picker_dense_cwd",
            render_dense_row_snapshot(
                /*show_all*/ false,
                Some(PathBuf::from(
                    "/Users/felipe.coury/code/codex.fcoury-session-picker/codex-rs"
                )),
                /*width*/ 100,
            )
        );
    }

    #[test]
    fn dense_session_snapshot_drops_metadata_when_narrow() {
        assert_snapshot!(
            "resume_picker_dense_narrow",
            render_dense_row_snapshot(
                /*show_all*/ true, /*filter_cwd*/ None, /*width*/ 48,
            )
        );
    }

    #[test]
    fn dense_session_line_prefers_thread_name_over_preview() {
        let mut row = dense_snapshot_row();
        row.preview = String::from("Raw conversation preview");
        row.thread_name = Some(String::from("Named session"));

        let loader = page_only_loader(|_| {});
        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ true,
            /*filter_cwd*/ None,
            SessionPickerAction::Resume,
        );
        state.relative_time_reference =
            Some(parse_timestamp_str("2026-04-28T18:00:00Z").expect("timestamp"));

        let rendered = render_dense_session_lines(
            &row, &state, /*is_selected*/ false, /*is_expanded*/ false,
            /*is_zebra*/ false, /*width*/ 100,
        )
        .into_iter()
        .map(|line| line.to_string())
        .collect::<Vec<_>>()
        .join("\n");

        assert!(rendered.contains("Named session"));
        assert!(!rendered.contains("Raw conversation preview"));
    }

    #[test]
    fn dense_selected_summary_line_uses_full_width_selection_style() {
        let line = dense_summary_line(DenseSummaryInput {
            unread: false,
            marker: selection_marker(/*is_selected*/ true, /*is_expanded*/ false),
            date: "15m ago",
            title: "Selected dense row",
            label_style: ThreadLabelStyle::Plain,
            thread_id: None,
            use_theme_colors: true,
            is_selected: true,
            is_zebra: false,
            width: 80,
        });

        assert_eq!(line.width(), 80);
        assert_eq!(line.style.fg, selected_session_style().fg);
        assert_eq!(line.spans[0].content, "› ");
    }

    #[test]
    fn dense_zebra_summary_line_uses_full_width_background() {
        let line = dense_summary_line(DenseSummaryInput {
            unread: false,
            marker: selection_marker(/*is_selected*/ false, /*is_expanded*/ false),
            date: "15m ago",
            title: "Zebra dense row",
            label_style: ThreadLabelStyle::Plain,
            thread_id: None,
            use_theme_colors: true,
            is_selected: false,
            is_zebra: true,
            width: 80,
        });

        assert_eq!(line.width(), 80);
        assert_eq!(line.style.bg, dense_zebra_style().bg);
    }

    #[test]
    fn comfortable_zebra_lines_use_full_width_background() {
        let loader = page_only_loader(|_| {});
        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ true,
            /*filter_cwd*/ None,
            SessionPickerAction::Resume,
        );
        state.relative_time_reference =
            Some(parse_timestamp_str("2026-05-02T12:00:00Z").expect("timestamp"));
        let row = make_row(
            "/tmp/a.jsonl",
            "2026-05-02T11:45:00Z",
            "Zebra comfortable row",
        );

        let lines = render_comfortable_session_lines(
            &row, &state, /*is_selected*/ false, /*is_expanded*/ false,
            /*is_zebra*/ true, /*width*/ 100,
        );

        assert_eq!(lines.len(), 2);
        assert!(lines.iter().all(|line| line.width() == 100));
        assert!(
            lines
                .iter()
                .all(|line| line.style.bg == dense_zebra_style().bg)
        );
    }

    #[test]
    fn dense_session_snapshot_uses_no_blank_lines_between_rows() {
        use crate::custom_terminal::Terminal;
        use crate::test_backend::VT100Backend;

        let loader = page_only_loader(|_| {});
        let mut first = dense_snapshot_row();
        first.preview = String::from("First dense row");
        let mut second = dense_snapshot_row();
        second.preview = String::from("Second dense row");
        second.git_branch = Some(String::from("fcoury/other-branch"));
        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ false,
            Some(PathBuf::from(
                "/Users/felipe.coury/code/codex.fcoury-session-picker/codex-rs",
            )),
            SessionPickerAction::Resume,
        );
        state.density = SessionListDensity::Dense;
        state.all_rows = vec![first.clone(), second.clone()];
        state.filtered_rows = vec![first, second];
        state.selected = 1;
        state.relative_time_reference =
            Some(parse_timestamp_str("2026-04-28T18:00:00Z").expect("timestamp"));

        let backend = VT100Backend::new(/*width*/ 80, /*height*/ 2);
        let mut terminal = Terminal::with_options(backend).expect("terminal");
        terminal.set_viewport_area(Rect::new(0, 0, 80, 2));

        {
            let mut frame = terminal.get_frame();
            let area = frame.area();
            render_list(&mut frame, area, &state);
        }
        terminal.flush().expect("flush");

        assert_snapshot!(
            "resume_picker_dense_no_blank_lines",
            terminal.backend().to_string()
        );
    }

    #[test]
    fn expanded_session_snapshot() {
        use crate::custom_terminal::Terminal;
        use crate::test_backend::VT100Backend;

        let loader = page_only_loader(|_| {});
        let thread_id =
            ThreadId::from_string("019dabc1-0ef5-7431-b81c-03037f51f62c").expect("thread id");
        let row = Row {
            backend_id: None,
            history_mode: None,
            path: Some(PathBuf::from("/tmp/a.jsonl")),
            preview: String::from("Investigate picker expansion"),
            thread_id: Some(thread_id),
            thread_name: None,
            created_at: parse_timestamp_str("2026-04-28T16:30:00Z"),
            updated_at: parse_timestamp_str("2026-04-28T17:45:00Z"),
            cwd: Some(PathBuf::from("/tmp/codex")),
            git_branch: Some(String::from("fcoury/session-picker")),
        };
        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ true,
            /*filter_cwd*/ None,
            SessionPickerAction::Resume,
        );
        state.clock_format = ClockFormat::TwelveHour;
        state.all_rows = vec![row.clone()];
        state.filtered_rows = vec![row];
        state.relative_time_reference =
            Some(parse_timestamp_str("2026-04-28T18:00:00Z").expect("timestamp"));
        state.expanded_thread_id = Some((state.backend_id, thread_id));
        state.transcript_previews.insert(
            (state.backend_id, thread_id),
            TranscriptPreviewState::Loaded(vec![
                TranscriptPreviewLine {
                    speaker: TranscriptPreviewSpeaker::User,
                    text: String::from("Show me the recent transcript"),
                },
                TranscriptPreviewLine {
                    speaker: TranscriptPreviewSpeaker::Assistant,
                    text: String::from(
                        r#"Here are the *last* lines: [docs](https://example.com) :codex-file-citation{path="/tmp/codex/report.xlsx"}."#,
                    ),
                },
            ]),
        );

        let width: u16 = 90;
        let height: u16 = 11;
        let backend = VT100Backend::new(width, height);
        let mut terminal = Terminal::with_options(backend).expect("terminal");
        terminal.set_viewport_area(Rect::new(0, 0, width, height));

        {
            let mut frame = terminal.get_frame();
            let area = frame.area();
            render_list(&mut frame, area, &state);
        }
        terminal.flush().expect("flush");

        let rendered = terminal
            .backend()
            .to_string()
            .lines()
            .map(str::trim_end)
            .collect::<Vec<_>>()
            .join("\n");

        assert_snapshot!("resume_picker_expanded_session", rendered);
    }

    #[test]
    fn narrow_session_snapshot() {
        use crate::custom_terminal::Terminal;
        use crate::test_backend::VT100Backend;

        let loader = page_only_loader(|_| {});
        let row = Row {
            backend_id: None,
            history_mode: None,
            path: Some(PathBuf::from("/tmp/a.jsonl")),
            preview: String::from("Investigate picker expansion"),
            thread_id: Some(
                ThreadId::from_string("019dabc1-0ef5-7431-b81c-03037f51f62c").expect("thread id"),
            ),
            thread_name: None,
            created_at: parse_timestamp_str("2026-04-28T16:30:00Z"),
            updated_at: parse_timestamp_str("2026-04-28T17:45:00Z"),
            cwd: Some(PathBuf::from("/tmp/codex")),
            git_branch: Some(String::from("fcoury/session-picker")),
        };
        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ true,
            /*filter_cwd*/ None,
            SessionPickerAction::Resume,
        );
        state.all_rows = vec![row.clone()];
        state.filtered_rows = vec![row];
        state.relative_time_reference =
            Some(parse_timestamp_str("2026-04-28T18:00:00Z").expect("timestamp"));

        let width: u16 = 58;
        let height: u16 = 6;
        let backend = VT100Backend::new(width, height);
        let mut terminal = Terminal::with_options(backend).expect("terminal");
        terminal.set_viewport_area(Rect::new(0, 0, width, height));

        {
            let mut frame = terminal.get_frame();
            let area = frame.area();
            render_list(&mut frame, area, &state);
        }
        terminal.flush().expect("flush");

        assert_snapshot!(
            "resume_picker_narrow_session",
            terminal.backend().to_string()
        );
    }

    #[test]
    fn session_list_more_indicators_snapshot() {
        use crate::custom_terminal::Terminal;
        use crate::test_backend::VT100Backend;

        let loader = page_only_loader(|_| {});
        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ true,
            /*filter_cwd*/ None,
            SessionPickerAction::Resume,
        );
        let now = parse_timestamp_str("2026-04-28T16:30:00Z").expect("timestamp");
        state.all_rows = (0..5)
            .map(|idx| Row {
                backend_id: None,
                history_mode: None,
                path: Some(PathBuf::from(format!("/tmp/{idx}.jsonl"))),
                preview: format!("item-{idx}"),
                thread_id: None,
                thread_name: None,
                created_at: Some(now - Duration::hours(idx)),
                updated_at: Some(now - Duration::minutes(idx * 5)),
                cwd: None,
                git_branch: None,
            })
            .collect();
        state.filtered_rows = state.all_rows.clone();
        state.relative_time_reference = Some(now);
        state.selected = 2;
        state.scroll_top = 1;
        state.update_viewport(/*rows*/ 6, /*width*/ 80);

        let width: u16 = 80;
        let height: u16 = 6;
        let backend = VT100Backend::new(width, height);
        let mut terminal = Terminal::with_options(backend).expect("terminal");
        terminal.set_viewport_area(Rect::new(0, 0, width, height));

        {
            let mut frame = terminal.get_frame();
            let area = frame.area();
            render_list(&mut frame, area, &state);
        }
        terminal.flush().expect("flush");

        assert_snapshot!(
            "resume_picker_more_indicators",
            terminal.backend().to_string()
        );
    }

    #[test]
    fn density_toggle_clears_stale_more_indicator() {
        use crate::custom_terminal::Terminal;
        use crate::test_backend::VT100Backend;

        let loader = page_only_loader(|_| {});
        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ true,
            /*filter_cwd*/ None,
            SessionPickerAction::Resume,
        );
        let now = parse_timestamp_str("2026-04-28T16:30:00Z").expect("timestamp");
        state.all_rows = (0..4)
            .map(|idx| Row {
                backend_id: None,
                history_mode: None,
                path: Some(PathBuf::from(format!("/tmp/{idx}.jsonl"))),
                preview: format!("item-{idx}"),
                thread_id: None,
                thread_name: None,
                created_at: Some(now - Duration::hours(idx)),
                updated_at: Some(now - Duration::minutes(idx * 5)),
                cwd: None,
                git_branch: None,
            })
            .collect();
        state.filtered_rows = state.all_rows.clone();
        state.relative_time_reference = Some(now);

        let width: u16 = 80;
        let height: u16 = 6;
        let backend = VT100Backend::new(width, height);
        let mut terminal = Terminal::with_options(backend).expect("terminal");
        terminal.set_viewport_area(Rect::new(0, 0, width, height));

        state.update_viewport(height as usize, width);
        {
            let mut frame = terminal.get_frame();
            let area = frame.area();
            render_list(&mut frame, area, &state);
        }
        terminal.flush().expect("flush");
        terminal.swap_buffers();
        assert!(terminal.backend().to_string().contains("↓ more"));

        state.density = SessionListDensity::Dense;
        state.update_viewport(height as usize, width);
        {
            let mut frame = terminal.get_frame();
            let area = frame.area();
            render_list(&mut frame, area, &state);
        }
        terminal.flush().expect("flush");

        assert!(!terminal.backend().to_string().contains("↓ more"));
    }

    #[test]
    fn pageless_scrolling_deduplicates_and_keeps_order() {
        let loader = page_only_loader(|_| {});
        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ true,
            /*filter_cwd*/ None,
            SessionPickerAction::Resume,
        );

        state.reset_pagination();
        state.ingest_page(page(
            vec![
                make_row("/tmp/a.jsonl", "2025-01-03T00:00:00Z", "third"),
                make_row("/tmp/b.jsonl", "2025-01-02T00:00:00Z", "second"),
            ],
            Some("2025-01-02T00:00:00Z"),
            /*num_scanned_files*/ 2,
            /*reached_scan_cap*/ false,
        ));

        state.ingest_page(page(
            vec![
                make_row("/tmp/a.jsonl", "2025-01-03T00:00:00Z", "duplicate"),
                make_row("/tmp/c.jsonl", "2025-01-01T00:00:00Z", "first"),
            ],
            Some("2025-01-01T00:00:00Z"),
            /*num_scanned_files*/ 2,
            /*reached_scan_cap*/ false,
        ));

        state.ingest_page(page(
            vec![make_row("/tmp/d.jsonl", "2024-12-31T23:00:00Z", "very old")],
            /*next_cursor*/ None,
            /*num_scanned_files*/ 1,
            /*reached_scan_cap*/ false,
        ));

        let previews: Vec<_> = state
            .filtered_rows
            .iter()
            .map(|row| row.preview.as_str())
            .collect();
        assert_eq!(previews, vec!["third", "second", "first", "very old"]);

        let unique_paths = state
            .filtered_rows
            .iter()
            .map(|row| row.path.clone())
            .collect::<std::collections::HashSet<_>>();
        assert_eq!(unique_paths.len(), 4);
    }

    #[test]
    fn page_ingestion_globally_sorts_rows_and_preserves_selection() {
        let loader = page_only_loader(|_| {});
        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ true,
            /*filter_cwd*/ None,
            SessionPickerAction::Resume,
        );
        state.sort_key = ThreadSortKey::CreatedAt;
        state.reset_pagination();
        state.ingest_page(page(
            vec![make_row(
                "/tmp/selected.jsonl",
                "2025-01-02T00:00:00Z",
                "selected",
            )],
            Some("2025-01-02T00:00:00Z"),
            /*num_scanned_files*/ 1,
            /*reached_scan_cap*/ false,
        ));

        let mut newest_update = make_row(
            "/tmp/newest-update.jsonl",
            "2025-01-01T00:00:00Z",
            "newest update",
        );
        newest_update.updated_at = parse_timestamp_str("2025-01-04T00:00:00Z");
        state.ingest_page(page(
            vec![
                make_row(
                    "/tmp/newest-created.jsonl",
                    "2025-01-03T00:00:00Z",
                    "newest created",
                ),
                newest_update,
            ],
            /*next_cursor*/ None,
            /*num_scanned_files*/ 2,
            /*reached_scan_cap*/ false,
        ));

        assert_eq!(
            state
                .filtered_rows
                .iter()
                .map(|row| row.preview.as_str())
                .collect::<Vec<_>>(),
            vec!["newest created", "selected", "newest update"]
        );
        assert_eq!(state.filtered_rows[state.selected].preview, "selected");

        state.sort_key = ThreadSortKey::UpdatedAt;
        state.ingest_page(page(
            Vec::new(),
            /*next_cursor*/ None,
            /*num_scanned_files*/ 0,
            /*reached_scan_cap*/ false,
        ));
        assert_eq!(
            state
                .filtered_rows
                .iter()
                .map(|row| row.preview.as_str())
                .collect::<Vec<_>>(),
            vec!["newest update", "newest created", "selected"]
        );
        assert_eq!(state.filtered_rows[state.selected].preview, "selected");
    }

    #[test]
    fn ensure_minimum_rows_prefetches_when_underfilled() {
        let recorded_requests: Arc<Mutex<Vec<PageLoadRequest>>> = Arc::new(Mutex::new(Vec::new()));
        let request_sink = recorded_requests.clone();
        let loader = page_only_loader(move |req: PageLoadRequest| {
            request_sink.lock().unwrap().push(req);
        });

        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ true,
            /*filter_cwd*/ None,
            SessionPickerAction::Resume,
        );
        state.reset_pagination();
        state.ingest_page(page(
            vec![
                make_row("/tmp/a.jsonl", "2025-01-01T00:00:00Z", "one"),
                make_row("/tmp/b.jsonl", "2025-01-02T00:00:00Z", "two"),
            ],
            Some("2025-01-03T00:00:00Z"),
            /*num_scanned_files*/ 2,
            /*reached_scan_cap*/ false,
        ));

        assert!(recorded_requests.lock().unwrap().is_empty());
        state.ensure_minimum_rows_for_view(/*minimum_rows*/ 10);
        let guard = recorded_requests.lock().unwrap();
        assert_eq!(guard.len(), 1);
        assert!(guard[0].search_token.is_none());
    }

    #[test]
    fn ensure_minimum_rows_does_not_prefetch_when_comfortable_cards_fill_view() {
        let recorded_requests: Arc<Mutex<Vec<PageLoadRequest>>> = Arc::new(Mutex::new(Vec::new()));
        let request_sink = recorded_requests.clone();
        let loader = page_only_loader(move |req: PageLoadRequest| {
            request_sink.lock().unwrap().push(req);
        });

        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ true,
            /*filter_cwd*/ None,
            SessionPickerAction::Resume,
        );
        state.reset_pagination();
        state.ingest_page(page(
            vec![
                make_row("/tmp/a.jsonl", "2025-01-01T00:00:00Z", "one"),
                make_row("/tmp/b.jsonl", "2025-01-02T00:00:00Z", "two"),
                make_row("/tmp/c.jsonl", "2025-01-03T00:00:00Z", "three"),
                make_row("/tmp/d.jsonl", "2025-01-04T00:00:00Z", "four"),
            ],
            Some("2025-01-05T00:00:00Z"),
            /*num_scanned_files*/ 4,
            /*reached_scan_cap*/ false,
        ));
        state.update_viewport(/*rows*/ 6, /*width*/ 80);

        state.ensure_minimum_rows_for_view(/*minimum_rows*/ 6);

        assert!(recorded_requests.lock().unwrap().is_empty());
    }

    #[test]
    fn ensure_minimum_rows_still_prefetches_when_dense_rows_underfill_view() {
        let recorded_requests: Arc<Mutex<Vec<PageLoadRequest>>> = Arc::new(Mutex::new(Vec::new()));
        let request_sink = recorded_requests.clone();
        let loader = page_only_loader(move |req: PageLoadRequest| {
            request_sink.lock().unwrap().push(req);
        });

        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ true,
            /*filter_cwd*/ None,
            SessionPickerAction::Resume,
        );
        state.density = SessionListDensity::Dense;
        state.reset_pagination();
        state.ingest_page(page(
            vec![
                make_row("/tmp/a.jsonl", "2025-01-01T00:00:00Z", "one"),
                make_row("/tmp/b.jsonl", "2025-01-02T00:00:00Z", "two"),
            ],
            Some("2025-01-03T00:00:00Z"),
            /*num_scanned_files*/ 2,
            /*reached_scan_cap*/ false,
        ));
        state.update_viewport(/*rows*/ 10, /*width*/ 80);

        state.ensure_minimum_rows_for_view(/*minimum_rows*/ 10);

        let guard = recorded_requests.lock().unwrap();
        assert_eq!(guard.len(), 1);
        assert!(guard[0].search_token.is_none());
    }

    #[test]
    fn list_viewport_width_matches_rendered_list_inset() {
        assert_eq!(list_viewport_width(/*width*/ 80), 76);
        assert_eq!(list_viewport_width(/*width*/ 3), 0);
    }

    #[tokio::test]
    async fn toggle_sort_key_reloads_with_new_sort() {
        let recorded_requests: Arc<Mutex<Vec<PageLoadRequest>>> = Arc::new(Mutex::new(Vec::new()));
        let request_sink = recorded_requests.clone();
        let loader = page_only_loader(move |req: PageLoadRequest| {
            request_sink.lock().unwrap().push(req);
        });

        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ true,
            /*filter_cwd*/ None,
            SessionPickerAction::Resume,
        );

        state.start_initial_load();
        {
            let guard = recorded_requests.lock().unwrap();
            assert_eq!(guard.len(), 1);
            assert_eq!(guard[0].sort_key, ThreadSortKey::UpdatedAt);
        }

        state
            .handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE))
            .await
            .unwrap();
        state
            .handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE))
            .await
            .unwrap();
        state
            .handle_key(KeyEvent::new(KeyCode::Char('l'), KeyModifiers::CONTROL))
            .await
            .unwrap();

        let guard = recorded_requests.lock().unwrap();
        assert_eq!(guard.len(), 2);
        assert_eq!(guard[1].sort_key, ThreadSortKey::CreatedAt);
    }

    #[tokio::test]
    async fn default_filter_focus_arrows_reload_with_new_filter() {
        let recorded_requests: Arc<Mutex<Vec<PageLoadRequest>>> = Arc::new(Mutex::new(Vec::new()));
        let request_sink = recorded_requests.clone();
        let loader = page_only_loader(move |req: PageLoadRequest| {
            request_sink.lock().unwrap().push(req);
        });

        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ false,
            Some(PathBuf::from("/tmp/project")),
            SessionPickerAction::Resume,
        );

        state.start_initial_load();
        {
            let guard = recorded_requests.lock().unwrap();
            assert_eq!(guard.len(), 1);
            assert_eq!(guard[0].cwd_filter, Some(PathBuf::from("/tmp/project")));
        }

        state
            .handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE))
            .await
            .unwrap();
        assert_eq!(state.filter_mode, SessionFilterMode::All);
        state.set_repo_filter_available(/*available*/ true);
        assert_eq!(state.filter_mode, SessionFilterMode::All);

        let cwd_filter = Some(Path::new("/tmp/project"));
        for (key, filter_mode, expected_cwd) in [
            (KeyCode::Left, SessionFilterMode::Repo, cwd_filter),
            (KeyCode::Left, SessionFilterMode::Cwd, cwd_filter),
            (KeyCode::Right, SessionFilterMode::Repo, cwd_filter),
            (KeyCode::Right, SessionFilterMode::All, None),
        ] {
            state
                .handle_key(KeyEvent::new(key, KeyModifiers::NONE))
                .await
                .unwrap();
            let guard = recorded_requests.lock().unwrap();
            let request = guard.last().expect("filter reload request");
            assert_eq!(
                (request.filter_mode, request.cwd_filter.as_deref()),
                (filter_mode, expected_cwd)
            );
        }
    }

    #[tokio::test]
    async fn all_filter_can_switch_back_to_cwd_when_cwd_candidate_exists() {
        let recorded_requests: Arc<Mutex<Vec<PageLoadRequest>>> = Arc::new(Mutex::new(Vec::new()));
        let request_sink = recorded_requests.clone();
        let loader = page_only_loader(move |req: PageLoadRequest| {
            request_sink.lock().unwrap().push(req);
        });

        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ true,
            Some(PathBuf::from("/tmp/project")),
            SessionPickerAction::Resume,
        );

        state.start_initial_load();
        {
            let guard = recorded_requests.lock().unwrap();
            assert_eq!(guard.len(), 1);
            assert_eq!(guard[0].cwd_filter, None);
        }

        state
            .handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE))
            .await
            .unwrap();

        let guard = recorded_requests.lock().unwrap();
        assert_eq!(guard.len(), 2);
        assert_eq!(guard[1].cwd_filter, Some(PathBuf::from("/tmp/project")));
    }

    #[tokio::test]
    async fn status_changes_when_directory_filter_is_unavailable() {
        let recorded_requests: Arc<Mutex<Vec<PageLoadRequest>>> = Arc::new(Mutex::new(Vec::new()));
        let request_sink = recorded_requests.clone();
        let loader = page_only_loader(move |req: PageLoadRequest| {
            request_sink.lock().unwrap().push(req);
        });

        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::Any,
            /*show_all*/ false,
            /*filter_cwd*/ None,
            SessionPickerAction::Resume,
        );

        assert_eq!(
            toolbar_for_width(&state, /*width*/ 80)
                .to_string()
                .matches("Cwd")
                .count(),
            0
        );

        state.start_initial_load();
        state
            .handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE))
            .await
            .unwrap();
        state
            .handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE))
            .await
            .unwrap();
        state
            .handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE))
            .await
            .unwrap();

        let guard = recorded_requests.lock().unwrap();
        assert_eq!(guard.len(), 2);
        assert_eq!(guard[0].status, SessionStatus::Active);
        assert_eq!(guard[0].cwd_filter, None);
        assert_eq!(guard[1].status, SessionStatus::Archived);
        assert_eq!(guard[1].cwd_filter, None);
    }

    #[tokio::test]
    async fn page_navigation_uses_view_rows() {
        let loader = page_only_loader(|_| {});
        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ true,
            /*filter_cwd*/ None,
            SessionPickerAction::Resume,
        );

        let mut items = Vec::new();
        for idx in 0..20 {
            let ts = format!("2025-01-{:02}T00:00:00Z", idx + 1);
            let preview = format!("item-{idx}");
            let path = format!("/tmp/item-{idx}.jsonl");
            items.push(make_row(&path, &ts, &preview));
        }

        state.reset_pagination();
        state.ingest_page(page(
            items, /*next_cursor*/ None, /*num_scanned_files*/ 20,
            /*reached_scan_cap*/ false,
        ));
        state.update_viewport(/*rows*/ 5, /*width*/ 80);

        assert_eq!(state.selected, 0);
        state
            .handle_key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE))
            .await
            .unwrap();
        assert_eq!(state.selected, 5);

        state
            .handle_key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE))
            .await
            .unwrap();
        assert_eq!(state.selected, 10);

        state
            .handle_key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE))
            .await
            .unwrap();
        assert_eq!(state.selected, 5);

        state
            .handle_key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE))
            .await
            .unwrap();
        assert_eq!(state.selected, 19);

        state
            .handle_key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE))
            .await
            .unwrap();
        assert_eq!(state.selected, 0);

        state.selected = 9;
        state.pending_page_down_target = Some(19);
        let newer_items = (20..50)
            .map(|idx| {
                let timestamp = format!("2026-01-{:02}T00:00:00Z", idx - 19);
                make_row(
                    &format!("/tmp/item-{idx}.jsonl"),
                    &timestamp,
                    &format!("item-{idx}"),
                )
            })
            .collect();
        state.ingest_page(page(
            newer_items,
            /*next_cursor*/ None,
            /*num_scanned_files*/ 30,
            /*reached_scan_cap*/ false,
        ));
        assert_eq!(state.selected, 39);
        assert_eq!(state.pending_page_down_target, Some(49));
    }

    #[tokio::test]
    async fn page_and_jump_navigation_use_list_keymap() {
        let loader = page_only_loader(|_| {});
        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ true,
            /*filter_cwd*/ None,
            SessionPickerAction::Resume,
        );
        state.keymap.list.page_down = vec![crate::key_hint::ctrl(KeyCode::Char('d'))];
        state.keymap.list.page_up = vec![crate::key_hint::ctrl(KeyCode::Char('u'))];
        state.keymap.list.jump_bottom = vec![crate::key_hint::ctrl(KeyCode::Char('y'))];
        state.keymap.list.jump_top = vec![crate::key_hint::ctrl(KeyCode::Char('a'))];

        let mut items = Vec::new();
        for idx in 0..20 {
            let ts = format!("2025-01-{:02}T00:00:00Z", idx + 1);
            let preview = format!("item-{idx}");
            let path = format!("/tmp/item-{idx}.jsonl");
            items.push(make_row(&path, &ts, &preview));
        }

        state.reset_pagination();
        state.ingest_page(page(
            items, /*next_cursor*/ None, /*num_scanned_files*/ 20,
            /*reached_scan_cap*/ false,
        ));
        state.update_viewport(/*rows*/ 5, /*width*/ 80);

        state
            .handle_key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE))
            .await
            .unwrap();
        assert_eq!(state.selected, 0);

        state
            .handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL))
            .await
            .unwrap();
        assert_eq!(state.selected, 5);

        state
            .handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL))
            .await
            .unwrap();
        assert_eq!(state.selected, 0);

        state
            .handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL))
            .await
            .unwrap();
        assert_eq!(state.selected, 19);

        state
            .handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL))
            .await
            .unwrap();
        assert_eq!(state.selected, 0);
    }

    #[tokio::test]
    async fn ctrl_c_exits_even_when_cancel_is_remapped_to_ctrl_c() {
        let loader = page_only_loader(|_| {});
        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ true,
            /*filter_cwd*/ None,
            SessionPickerAction::Resume,
        );
        state.keymap.list.cancel = vec![crate::key_hint::ctrl(KeyCode::Char('c'))];

        let selection = state
            .handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL))
            .await
            .unwrap();

        assert!(matches!(selection, Some(SessionSelection::Exit)));
    }

    #[tokio::test]
    async fn end_jumps_to_last_known_row_and_starts_loading_more() {
        let recorded_requests: Arc<Mutex<Vec<PageLoadRequest>>> = Arc::new(Mutex::new(Vec::new()));
        let request_sink = recorded_requests.clone();
        let loader = page_only_loader(move |req: PageLoadRequest| {
            request_sink.lock().unwrap().push(req);
        });
        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ true,
            /*filter_cwd*/ None,
            SessionPickerAction::Resume,
        );

        let items = (0..10)
            .map(|idx| {
                make_row(
                    &format!("/tmp/{idx}.jsonl"),
                    "2026-05-02T12:00:00Z",
                    &format!("row {idx}"),
                )
            })
            .collect();
        state.reset_pagination();
        state.ingest_page(page(
            items,
            Some("cursor-1"),
            /*num_scanned_files*/ 10,
            /*reached_scan_cap*/ false,
        ));
        state.update_viewport(/*rows*/ 5, /*width*/ 80);

        state
            .handle_key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE))
            .await
            .unwrap();

        assert_eq!(state.selected, 9);
        assert!(state.pagination.is_loading());
        assert_eq!(recorded_requests.lock().unwrap().len(), 1);
        assert_eq!(
            picker_footer_progress_label(&state, /*list_height*/ 5, /*width*/ 80),
            " 10 / 10… · 100% "
        );
    }

    #[tokio::test]
    async fn enter_on_row_without_resolvable_thread_id_shows_inline_error() {
        let loader = page_only_loader(|_| {});
        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ true,
            /*filter_cwd*/ None,
            SessionPickerAction::Resume,
        );

        let row = Row {
            backend_id: None,
            history_mode: None,
            path: Some(PathBuf::from("/tmp/missing.jsonl")),
            preview: String::from("missing metadata"),
            thread_id: None,
            thread_name: None,
            created_at: None,
            updated_at: None,
            cwd: None,
            git_branch: None,
        };
        state.all_rows = vec![row.clone()];
        state.filtered_rows = vec![row];

        let selection = state
            .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .await
            .expect("enter should not abort the picker");

        assert!(selection.is_none());
        assert_eq!(
            state.inline_error,
            Some(String::from(
                "Failed to read session metadata from /tmp/missing.jsonl"
            ))
        );
    }

    #[tokio::test]
    async fn enter_on_pathless_thread_uses_thread_id() {
        let loader = page_only_loader(|_| {});
        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ true,
            /*filter_cwd*/ None,
            SessionPickerAction::Resume,
        );
        let thread_id = ThreadId::new();
        let row = Row {
            backend_id: None,
            history_mode: None,
            path: None,
            preview: String::from("pathless thread"),
            thread_id: Some(thread_id),
            thread_name: None,
            created_at: None,
            updated_at: None,
            cwd: None,
            git_branch: None,
        };
        state.all_rows = vec![row.clone()];
        state.filtered_rows = vec![row];

        let selection = state
            .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .await
            .expect("enter should not abort the picker");

        match selection {
            Some(SessionSelection::Resume(SessionTarget {
                backend_id: _,
                path: None,
                thread_id: selected_thread_id,
                cwd: None,
                history_mode: None,
            })) => assert_eq!(selected_thread_id, thread_id),
            other => panic!("unexpected selection: {other:?}"),
        }
    }

    #[test]
    fn app_server_row_keeps_pathless_threads() {
        let thread_id = ThreadId::new();
        let thread = Thread {
            originator: None,
            environments: None,
            id: thread_id.to_string(),
            extra: None,
            session_id: thread_id.to_string(),
            forked_from_id: None,
            attached_to_thread_id: None,
            parent_thread_id: None,
            preview: String::from("remote thread"),
            ephemeral: false,
            section: None,
            section_entered_at: None,
            project_id: None,
            daybreak_enabled: None,
            daybreak_program_propagation_enrolled: None,
            history_mode: Default::default(),
            model_provider: String::from("openai"),
            model: None,
            reasoning_effort: None,
            created_at: 1,
            updated_at: 2,
            recency_at: Some(2),
            status: codex_app_server_protocol::ThreadStatus::Idle,
            path: None,
            cwd: test_path_buf("/tmp").abs().into(),
            cli_version: String::from("0.0.0"),
            source: codex_app_server_protocol::SessionSource::Cli,
            can_accept_direct_input: None,
            thread_source: None,
            agent_nickname: None,
            agent_role: None,
            git_info: None,
            name: Some(String::from("Named thread")),
            turns: Vec::new(),
        };

        let row = row_from_app_server_thread(thread).expect("row should be preserved");

        assert_eq!(row.path, None);
        assert_eq!(row.thread_id, Some(thread_id));
        assert_eq!(row.thread_name, Some(String::from("Named thread")));
    }

    #[test]
    fn thread_to_transcript_cells_renders_core_message_types() {
        use crate::thread_transcript::thread_to_transcript_cells;

        let thread_id = ThreadId::new();
        let mut thread = Thread {
            originator: None,
            environments: None,
            id: thread_id.to_string(),
            extra: None,
            session_id: thread_id.to_string(),
            forked_from_id: None,
            attached_to_thread_id: None,
            parent_thread_id: None,
            preview: String::from("preview"),
            ephemeral: false,
            section: None,
            section_entered_at: None,
            project_id: None,
            daybreak_enabled: None,
            daybreak_program_propagation_enrolled: None,
            history_mode: Default::default(),
            model_provider: String::from("openai"),
            model: None,
            reasoning_effort: None,
            created_at: 1,
            updated_at: 2,
            recency_at: Some(2),
            status: codex_app_server_protocol::ThreadStatus::Idle,
            path: None,
            cwd: test_path_buf("/tmp").abs().into(),
            cli_version: String::from("0.0.0"),
            source: codex_app_server_protocol::SessionSource::Cli,
            can_accept_direct_input: None,
            thread_source: None,
            agent_nickname: None,
            agent_role: None,
            git_info: None,
            name: None,
            turns: vec![codex_app_server_protocol::Turn {
                id: String::from("turn-1"),
                client_turn_id: None,
                root_turn_id: None,
                items_view: codex_app_server_protocol::TurnItemsView::Full,
                items: vec![
                    ThreadItem::untimed(ThreadItemPayload::UserMessage {
                        id: String::from("user-1"),
                        client_id: None,
                        content: vec![codex_app_server_protocol::UserInput::Text {
                            text: String::from("hello from user"),
                            text_elements: Vec::new(),
                        }],
                    }),
                    ThreadItem::untimed(ThreadItemPayload::AgentMessage {
                        file_environment: None,
                        moderation: None,
                        id: String::from("agent-1"),
                        text: String::from("hello from assistant"),
                        phase: None,
                        memory_citation: None,
                        delivery: None,
                        questions: None,
                        intelligent_ui: None,
                    }),
                    ThreadItem::untimed(ThreadItemPayload::Plan {
                        id: String::from("plan-1"),
                        text: String::from("1. Do the thing"),
                    }),
                ],
                status: codex_app_server_protocol::TurnStatus::Completed,
                error: None,
                started_at: None,
                completed_at: None,
                duration_ms: None,
            }],
        };

        thread.turns.push(codex_app_server_protocol::Turn {
            id: String::from("turn-2"),
            items: Vec::new(),
            status: codex_app_server_protocol::TurnStatus::Failed,
            error: Some(codex_app_server_protocol::TurnError {
                message: String::from("Connection lost"),
                codex_error_info: None,
                additional_details: None,
                misalignment: None,
            }),
            ..thread.turns[0].clone()
        });
        let rendered = thread_to_transcript_cells(
            thread,
            RawReasoningVisibility::Visible,
            /*config*/ None,
        )
        .into_iter()
        .flat_map(|cell| cell.transcript_lines(/*width*/ 80))
        .map(|line| line.to_string())
        .collect::<Vec<_>>()
        .join("\n");

        assert!(rendered.contains("hello from user"));
        assert!(rendered.contains("hello from assistant"));
        assert!(rendered.contains("Proposed Plan"));
        assert!(rendered.contains("Do the thing"));
        insta::assert_snapshot!(rendered.lines().last().unwrap(), @"■ Connection lost");
    }

    #[test]
    fn thread_to_transcript_cells_hides_raw_reasoning_when_not_enabled() {
        use crate::thread_transcript::thread_to_transcript_cells;

        let thread_id = ThreadId::new();
        let thread = Thread {
            originator: None,
            environments: None,
            id: thread_id.to_string(),
            extra: None,
            session_id: thread_id.to_string(),
            forked_from_id: None,
            attached_to_thread_id: None,
            parent_thread_id: None,
            preview: String::from("preview"),
            ephemeral: false,
            section: None,
            section_entered_at: None,
            project_id: None,
            daybreak_enabled: None,
            daybreak_program_propagation_enrolled: None,
            history_mode: Default::default(),
            model_provider: String::from("openai"),
            model: None,
            reasoning_effort: None,
            created_at: 1,
            updated_at: 2,
            recency_at: Some(2),
            status: codex_app_server_protocol::ThreadStatus::Idle,
            path: None,
            cwd: test_path_buf("/tmp").abs().into(),
            cli_version: String::from("0.0.0"),
            source: codex_app_server_protocol::SessionSource::Cli,
            can_accept_direct_input: None,
            thread_source: None,
            agent_nickname: None,
            agent_role: None,
            git_info: None,
            name: None,
            turns: vec![codex_app_server_protocol::Turn {
                id: String::from("turn-1"),
                client_turn_id: None,
                root_turn_id: None,
                items_view: codex_app_server_protocol::TurnItemsView::Full,
                items: vec![ThreadItem::untimed(ThreadItemPayload::Reasoning {
                    id: String::from("reasoning-1"),
                    summary: Vec::new(),
                    content: vec![String::from("private raw chain of thought")],
                })],
                status: codex_app_server_protocol::TurnStatus::Completed,
                error: None,
                started_at: None,
                completed_at: None,
                duration_ms: None,
            }],
        };

        let hidden = thread_to_transcript_cells(
            thread.clone(),
            RawReasoningVisibility::Hidden,
            /*config*/ None,
        )
        .into_iter()
        .flat_map(|cell| cell.transcript_lines(/*width*/ 80))
        .map(|line| line.to_string())
        .collect::<Vec<_>>()
        .join("\n");
        let visible = thread_to_transcript_cells(
            thread,
            RawReasoningVisibility::Visible,
            /*config*/ None,
        )
        .into_iter()
        .flat_map(|cell| cell.transcript_lines(/*width*/ 80))
        .map(|line| line.to_string())
        .collect::<Vec<_>>()
        .join("\n");

        assert!(!hidden.contains("private raw chain of thought"));
        assert!(visible.contains("private raw chain of thought"));
    }

    #[test]
    fn thread_to_transcript_cells_retains_summary_and_raw_reasoning_when_enabled() {
        use crate::thread_transcript::thread_to_transcript_cells;

        let thread_id = ThreadId::new();
        let thread = Thread {
            originator: None,
            environments: None,
            id: thread_id.to_string(),
            extra: None,
            session_id: thread_id.to_string(),
            forked_from_id: None,
            attached_to_thread_id: None,
            parent_thread_id: None,
            preview: String::from("preview"),
            ephemeral: false,
            section: None,
            section_entered_at: None,
            project_id: None,
            daybreak_enabled: None,
            daybreak_program_propagation_enrolled: None,
            history_mode: Default::default(),
            model_provider: String::from("openai"),
            model: None,
            reasoning_effort: None,
            created_at: 1,
            updated_at: 2,
            recency_at: Some(2),
            status: codex_app_server_protocol::ThreadStatus::Idle,
            path: None,
            cwd: test_path_buf("/tmp").abs().into(),
            cli_version: String::from("0.0.0"),
            source: codex_app_server_protocol::SessionSource::Cli,
            can_accept_direct_input: None,
            thread_source: None,
            agent_nickname: None,
            agent_role: None,
            git_info: None,
            name: None,
            turns: vec![codex_app_server_protocol::Turn {
                id: String::from("turn-1"),
                client_turn_id: None,
                root_turn_id: None,
                items_view: codex_app_server_protocol::TurnItemsView::Full,
                items: vec![ThreadItem::untimed(ThreadItemPayload::Reasoning {
                    id: String::from("reasoning-1"),
                    summary: vec![String::from("public summary")],
                    content: vec![String::from("raw reasoning content")],
                })],
                status: codex_app_server_protocol::TurnStatus::Completed,
                error: None,
                started_at: None,
                completed_at: None,
                duration_ms: None,
            }],
        };

        let rendered = thread_to_transcript_cells(
            thread,
            RawReasoningVisibility::Visible,
            /*config*/ None,
        )
        .into_iter()
        .flat_map(|cell| cell.transcript_lines(/*width*/ 80))
        .map(|line| line.to_string())
        .collect::<Vec<_>>()
        .join("\n");

        assert_eq!(rendered, "• public summary\n  \n  raw reasoning content");
    }

    #[tokio::test]
    async fn moving_to_last_card_scrolls_when_cards_exceed_viewport() {
        let loader = page_only_loader(|_| {});
        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ true,
            /*filter_cwd*/ None,
            SessionPickerAction::Resume,
        );

        let mut items = Vec::new();
        for idx in 0..3 {
            let ts = format!("2025-02-{:02}T00:00:00Z", idx + 1);
            let preview = format!("item-{idx}");
            let path = format!("/tmp/item-{idx}.jsonl");
            items.push(make_row(&path, &ts, &preview));
        }

        state.reset_pagination();
        state.ingest_page(page(
            items, /*next_cursor*/ None, /*num_scanned_files*/ 3,
            /*reached_scan_cap*/ false,
        ));
        state.update_viewport(/*rows*/ 5, /*width*/ 80);

        state
            .handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE))
            .await
            .unwrap();
        assert_eq!(state.scroll_top, 1);

        state
            .handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE))
            .await
            .unwrap();

        assert_eq!(state.selected, 2);
        assert_eq!(state.scroll_top, 2);
    }

    #[tokio::test]
    async fn up_from_bottom_keeps_viewport_stable_when_card_remains_visible() {
        let loader = page_only_loader(|_| {});
        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ true,
            /*filter_cwd*/ None,
            SessionPickerAction::Resume,
        );

        let mut items = Vec::new();
        for idx in 0..10 {
            let ts = format!("2025-02-{:02}T00:00:00Z", idx + 1);
            let preview = format!("item-{idx}");
            let path = format!("/tmp/item-{idx}.jsonl");
            items.push(make_row(&path, &ts, &preview));
        }

        state.reset_pagination();
        state.ingest_page(page(
            items, /*next_cursor*/ None, /*num_scanned_files*/ 10,
            /*reached_scan_cap*/ false,
        ));
        state.update_viewport(/*rows*/ 5, /*width*/ 80);

        state.selected = state.filtered_rows.len().saturating_sub(1);
        state.ensure_selected_visible();

        let initial_top = state.scroll_top;
        assert_eq!(initial_top, state.filtered_rows.len().saturating_sub(1));

        state
            .handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE))
            .await
            .unwrap();

        assert_eq!(state.scroll_top, initial_top.saturating_sub(1));
        assert_eq!(state.selected, state.filtered_rows.len().saturating_sub(2));
    }

    #[tokio::test]
    async fn up_scrolls_only_after_crossing_top_edge() {
        let loader = page_only_loader(|_| {});
        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ true,
            /*filter_cwd*/ None,
            SessionPickerAction::Resume,
        );

        let mut items = Vec::new();
        for idx in 0..10 {
            let ts = format!("2025-02-{:02}T00:00:00Z", idx + 1);
            let preview = format!("item-{idx}");
            let path = format!("/tmp/item-{idx}.jsonl");
            items.push(make_row(&path, &ts, &preview));
        }

        state.reset_pagination();
        state.ingest_page(page(
            items, /*next_cursor*/ None, /*num_scanned_files*/ 10,
            /*reached_scan_cap*/ false,
        ));
        state.update_viewport(/*rows*/ 5, /*width*/ 80);
        state.selected = 8;
        state.scroll_top = 8;

        state
            .handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE))
            .await
            .unwrap();

        assert_eq!(state.selected, 7);
        assert_eq!(state.scroll_top, 7);
    }

    #[test]
    fn list_reports_more_rows_above_and_below() {
        let loader = page_only_loader(|_| {});
        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ true,
            /*filter_cwd*/ None,
            SessionPickerAction::Resume,
        );

        let mut items = Vec::new();
        for idx in 0..5 {
            let ts = format!("2025-02-{:02}T00:00:00Z", idx + 1);
            let preview = format!("item-{idx}");
            let path = format!("/tmp/item-{idx}.jsonl");
            items.push(make_row(&path, &ts, &preview));
        }

        state.reset_pagination();
        state.ingest_page(page(
            items, /*next_cursor*/ None, /*num_scanned_files*/ 5,
            /*reached_scan_cap*/ false,
        ));
        state.update_viewport(/*rows*/ 5, /*width*/ 80);

        assert!(!state.has_more_above());
        assert!(state.has_more_below(/*viewport_height*/ 5));

        state.scroll_top = 2;

        assert!(state.has_more_above());
        assert!(state.has_more_below(/*viewport_height*/ 5));
    }

    #[tokio::test]
    async fn set_query_loads_until_match_and_respects_scan_cap() {
        let recorded_requests: Arc<Mutex<Vec<PageLoadRequest>>> = Arc::new(Mutex::new(Vec::new()));
        let request_sink = recorded_requests.clone();
        let loader = page_only_loader(move |req: PageLoadRequest| {
            request_sink.lock().unwrap().push(req);
        });

        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ true,
            /*filter_cwd*/ None,
            SessionPickerAction::Resume,
        );
        state.reset_pagination();
        state.ingest_page(page(
            vec![make_row(
                "/tmp/start.jsonl",
                "2025-01-01T00:00:00Z",
                "alpha",
            )],
            Some("2025-01-02T00:00:00Z"),
            /*num_scanned_files*/ 1,
            /*reached_scan_cap*/ false,
        ));
        recorded_requests.lock().unwrap().clear();

        state.set_query("target".to_string());
        let first_request = {
            let guard = recorded_requests.lock().unwrap();
            assert_eq!(guard.len(), 1);
            guard[0].clone()
        };
        state.set_query("later".to_string());
        assert_eq!(recorded_requests.lock().unwrap().len(), 1);

        state
            .handle_background_event(BackgroundEvent::Page {
                request_token: first_request.request_token,
                search_token: first_request.search_token,
                mode: first_request.mode,
                page: Ok(page(
                    vec![make_row("/tmp/beta.jsonl", "2025-01-02T00:00:00Z", "beta")],
                    Some("2025-01-03T00:00:00Z"),
                    /*num_scanned_files*/ 5,
                    /*reached_scan_cap*/ false,
                )),
            })
            .await
            .unwrap();

        let second_request = {
            let guard = recorded_requests.lock().unwrap();
            assert_eq!(guard.len(), 2);
            guard[1].clone()
        };
        assert!(state.search_state.is_active());
        assert!(state.filtered_rows.is_empty());

        state
            .handle_background_event(BackgroundEvent::Page {
                request_token: second_request.request_token,
                search_token: second_request.search_token,
                mode: second_request.mode,
                page: Ok(page(
                    vec![make_row(
                        "/tmp/match.jsonl",
                        "2025-01-03T00:00:00Z",
                        "later log",
                    )],
                    Some("2025-01-04T00:00:00Z"),
                    /*num_scanned_files*/ 7,
                    /*reached_scan_cap*/ false,
                )),
            })
            .await
            .unwrap();

        assert!(!state.filtered_rows.is_empty());
        assert!(!state.search_state.is_active());

        recorded_requests.lock().unwrap().clear();
        state.set_query("missing".to_string());
        let active_request = {
            let guard = recorded_requests.lock().unwrap();
            assert_eq!(guard.len(), 1);
            guard[0].clone()
        };

        state
            .handle_background_event(BackgroundEvent::Page {
                request_token: second_request.request_token,
                search_token: second_request.search_token,
                mode: second_request.mode,
                page: Ok(page(
                    Vec::new(),
                    /*next_cursor*/ None,
                    /*num_scanned_files*/ 0,
                    /*reached_scan_cap*/ false,
                )),
            })
            .await
            .unwrap();
        assert_eq!(recorded_requests.lock().unwrap().len(), 1);

        let mut pending_page = page(
            Vec::new(),
            /*next_cursor*/ None,
            /*num_scanned_files*/ 3,
            /*reached_scan_cap*/ false,
        );
        pending_page.next_cursor = Some(PageCursor::SourcesPending);
        state
            .handle_background_event(BackgroundEvent::Page {
                request_token: active_request.request_token,
                search_token: active_request.search_token,
                mode: active_request.mode,
                page: Ok(pending_page),
            })
            .await
            .unwrap();
        assert!(state.search_state.is_active());
        assert_eq!(recorded_requests.lock().unwrap().len(), 1);
        state.set_query("updated".to_string());
        assert!(state.search_state.is_active());
        assert_eq!(recorded_requests.lock().unwrap().len(), 1);

        state
            .handle_background_event(BackgroundEvent::PartialPage {
                listing_token: state.listing_token,
                page: page(
                    vec![make_row("/s", "2025-01-04T00:00:00Z", "slow")],
                    Some("2025-01-05T00:00:00Z"),
                    /*num_scanned_files*/ 1,
                    /*reached_scan_cap*/ false,
                ),
            })
            .await
            .unwrap();
        assert_eq!(recorded_requests.lock().unwrap().len(), 2);
        state.pagination.reached_scan_cap = true;
        state.continue_search_if_needed();

        assert!(state.filtered_rows.is_empty());
        assert!(!state.search_state.is_active());
        assert!(state.pagination.reached_scan_cap);
    }

    #[tokio::test]
    async fn paste_appends_to_existing_query() {
        let loader = page_only_loader(|_| {});
        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ true,
            /*filter_cwd*/ None,
            SessionPickerAction::Resume,
        );
        state.query = String::from("resize");

        state.handle_paste(String::from("results"));

        assert_eq!(state.query, "resize results");
    }

    #[tokio::test]
    async fn whitespace_only_paste_is_ignored() {
        let loader = page_only_loader(|_| {});
        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ true,
            /*filter_cwd*/ None,
            SessionPickerAction::Resume,
        );
        state.query = String::from("resize");

        state.handle_paste(String::from("  \n\t  "));

        assert_eq!(state.query, "resize");
    }

    #[tokio::test]
    async fn paste_uses_existing_search_loading_path() {
        let recorded_requests: Arc<Mutex<Vec<PageLoadRequest>>> = Arc::new(Mutex::new(Vec::new()));
        let request_sink = recorded_requests.clone();
        let loader = page_only_loader(move |req: PageLoadRequest| {
            request_sink.lock().unwrap().push(req);
        });

        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ true,
            /*filter_cwd*/ None,
            SessionPickerAction::Resume,
        );
        state.reset_pagination();
        state.ingest_page(page(
            vec![make_row(
                "/tmp/start.jsonl",
                "2025-01-01T00:00:00Z",
                "alpha",
            )],
            Some("2025-01-02T00:00:00Z"),
            /*num_scanned_files*/ 1,
            /*reached_scan_cap*/ false,
        ));
        recorded_requests.lock().unwrap().clear();

        state.handle_paste(String::from("target"));

        let guard = recorded_requests.lock().unwrap();
        assert_eq!(state.query, "target");
        assert_eq!(guard.len(), 1);
        assert!(guard[0].search_token.is_some());
    }

    #[tokio::test]
    async fn esc_with_empty_query_starts_fresh() {
        let loader = page_only_loader(|_| {});
        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ true,
            /*filter_cwd*/ None,
            SessionPickerAction::Resume,
        );

        let selection = state
            .handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
            .await
            .expect("handle key");

        assert!(matches!(selection, Some(SessionSelection::StartFresh)));
    }

    #[tokio::test]
    async fn esc_with_query_clears_search_and_preserves_selected_result() {
        let loader = page_only_loader(|_| {});
        let mut state = PickerState::new(
            crate::backend_id::BackendId::new(),
            FrameRequester::test_dummy(),
            loader,
            ProviderFilter::MatchDefault(String::from("openai")),
            /*show_all*/ true,
            /*filter_cwd*/ None,
            SessionPickerAction::Resume,
        );
        state.reset_pagination();
        state.ingest_page(page(
            vec![
                make_row("/tmp/alpha.jsonl", "2025-01-03T00:00:00Z", "alpha"),
                make_row("/tmp/beta.jsonl", "2025-01-02T00:00:00Z", "beta"),
            ],
            /*next_cursor*/ None,
            /*num_scanned_files*/ 2,
            /*reached_scan_cap*/ false,
        ));
        state.set_query(String::from("beta"));

        let selection = state
            .handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
            .await
            .expect("handle key");

        assert!(selection.is_none());
        assert!(state.query.is_empty());
        assert_eq!(state.filtered_rows.len(), 2);
        assert_eq!(
            state.filtered_rows[state.selected].path.as_deref(),
            Some(Path::new("/tmp/beta.jsonl"))
        );
    }
}
