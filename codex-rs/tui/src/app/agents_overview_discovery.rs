//! Demand-driven history discovery. Each source retains its cursor and unshown rows.
//! Cloud refresh walks the displayed history independently of Show more.
//! Each new query scans the active backend from the start with its own paging cursor.

use super::App;
use crate::app_event::AppEvent;
use crate::app_server_session::AppServerSession;
use crate::app_server_session::discovery_originators;
use crate::backend_id::BackendId;
use codex_app_server_client::AppServerRequestHandle;
use codex_app_server_client::TypedRequestError;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::RequestId;
use codex_app_server_protocol::SessionSource;
use codex_app_server_protocol::Thread;
use codex_app_server_protocol::ThreadListParams;
use codex_app_server_protocol::ThreadListResponse;
use codex_app_server_protocol::ThreadSortKey;
use codex_app_server_protocol::ThreadSourceKind;
use codex_protocol::ThreadId;
use codex_protocol::protocol::SubAgentSource;
use codex_state::PINNED_THREAD_SECTION_ID;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::sync::PoisonError;
use tokio_util::task::AbortOnDropHandle;
use uuid::Uuid;

const PAGE_SIZE: u32 = 10;
const NO_STATE_DB: &str = "state DB unavailable for section-ordered thread listing";

// Pair each row with its batched receipt before buffering or merging source pages.
fn listed_threads(page: ThreadListResponse) -> impl Iterator<Item = (Thread, bool)> {
    page.data.into_iter().map(move |thread| {
        let unread = page
            .read_states
            .as_ref()
            .and_then(|states| states.get(&thread.id))
            .is_some_and(|state| state.first_unread.is_some());
        (thread, unread)
    })
}

pub(crate) async fn list_pinned_threads(
    handle: &AppServerRequestHandle,
    archived: bool,
) -> Result<Option<Vec<(Thread, bool)>>, String> {
    let mut threads = Vec::new();
    let cloud = matches!(handle, AppServerRequestHandle::Cloud(_));
    // Hosted discovery filters by originator and has no separate Exec/AppServer source.
    let other = (!cloud).then(|| vec![ThreadSourceKind::Exec, ThreadSourceKind::AppServer]);
    for source_kinds in std::iter::once(Vec::new()).chain(other) {
        let mut cursor = None;
        let mut seen_cursors = HashSet::new();
        loop {
            let result = handle
                .request_typed::<ThreadListResponse>(ClientRequest::ThreadList {
                    request_id: RequestId::String(Uuid::new_v4().to_string()),
                    params: ThreadListParams {
                        include_attached_threads: false,
                        current_account_only: true,
                        included_thread_ids: None,
                        excluded_thread_ids: None,
                        originators: discovery_originators(handle),
                        cursor: cursor.clone(),
                        limit: Some(100),
                        attached_to_thread_id: None,
                        sort_key: Some(ThreadSortKey::SectionPosition),
                        sort_direction: None,
                        model_providers: Some(Vec::new()),
                        source_kinds: Some(source_kinds.clone()),
                        archived: Some(archived),
                        section_id: Some(Some(PINNED_THREAD_SECTION_ID.to_string())),
                        project_id: None,
                        parent_thread_id: None,
                        ancestor_thread_id: None,
                        cwd: None,
                        use_state_db_only: true,
                        search_term: None,
                    },
                })
                .await;
            match result {
                Ok(page) => {
                    let next_cursor = page.next_cursor.clone();
                    threads.extend(
                        listed_threads(page).filter(|(thread, _)| supports_pinning(thread, cloud)),
                    );
                    let Some(next_cursor) = next_cursor else {
                        break;
                    };
                    if !seen_cursors.insert(next_cursor.clone()) {
                        return Err("Pinned history returned a repeated cursor".to_string());
                    }
                    cursor = Some(next_cursor);
                }
                Err(TypedRequestError::Server { source, .. })
                    if matches!(source.code, -32602..=-32600)
                        || (archived
                            && source.code == -32603
                            && source.message.ends_with(NO_STATE_DB)) =>
                {
                    return Ok(None);
                }
                Err(error) => return Err(error.to_string()),
            }
        }
    }
    Ok(Some(threads))
}

pub(super) fn is_visible_in_agents_overview(thread: &Thread) -> bool {
    !thread.ephemeral && thread.attached_to_thread_id.is_none()
}

pub(super) fn is_overview_root(thread: &Thread) -> bool {
    is_visible_in_agents_overview(thread)
        && thread.parent_thread_id.is_none()
        && !matches!(
            thread.source,
            SessionSource::SubAgent(SubAgentSource::ThreadSpawn { .. })
        )
}

pub(super) fn supports_pinning(thread: &Thread, cloud: bool) -> bool {
    if !is_overview_root(thread) {
        return false;
    }
    let source = &thread.source;
    if cloud {
        return !matches!(source, SessionSource::SubAgent(_))
            && thread.originator.as_deref().is_some_and(|origin| {
                crate::app_server_session::CLOUD_ORIGINATORS.contains(&origin)
            });
    }
    supports_shared_pinning(source)
}

pub(super) fn supports_shared_pinning(source: &SessionSource) -> bool {
    matches!(
        source,
        SessionSource::Cli | SessionSource::VsCode | SessionSource::Exec | SessionSource::AppServer
    ) || matches!(source, SessionSource::Custom(source) if matches!(source.as_str(), "atlas" | "chatgpt"))
}

#[derive(Clone, Debug)]
struct FirstPage {
    newest: i64,
    oldest: i64,
    continuation: Option<(String, String)>,
}

#[derive(Clone, Debug)]
struct SourcePage {
    cursor: Option<String>,
    rows: VecDeque<(Thread, bool)>,
    first_page: Option<FirstPage>,
    exhausted: bool,
    sort_key: ThreadSortKey,
    page_size: u32,
    archived: bool,
}

impl Default for SourcePage {
    fn default() -> Self {
        Self {
            cursor: None,
            rows: VecDeque::new(),
            first_page: None,
            exhausted: false,
            sort_key: ThreadSortKey::RecencyAt,
            page_size: PAGE_SIZE,
            archived: false,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct AgentsOverviewDiscovery {
    sources: [SourcePage; 2],
    // Oldest row delivered by Cloud history discovery.
    cloud_frontier: Option<(i64, String)>,
    cloud_refresh: Option<SourcePage>,
    pub(super) listed_startup: Option<ThreadId>,
    pub(super) fresh_cloud_page_ids: Vec<ThreadId>,
}

impl AgentsOverviewDiscovery {
    pub(super) fn has_more(&self) -> bool {
        self.sources
            .iter()
            .any(|source| !source.exhausted || !source.rows.is_empty())
    }

    async fn next_batch(
        &mut self,
        handle: &AppServerRequestHandle,
        limit: usize,
        search_sort: Option<HistorySort>,
    ) -> (Vec<(Thread, bool)>, bool) {
        let timestamp = |thread: &Thread| match search_sort {
            Some(sort) => sort.timestamp(thread),
            None => thread.recency_at.unwrap_or(thread.updated_at),
        };
        let [interactive, other] = &mut self.sources;
        // Cloud does not support filtering its task list to Exec and AppServer threads.
        if matches!(handle, AppServerRequestHandle::Cloud(_)) {
            other.exhausted = true;
        }
        let (left, right) = tokio::join!(
            interactive.fill(handle, Vec::new()),
            other.fill(
                handle,
                vec![ThreadSourceKind::Exec, ThreadSourceKind::AppServer]
            ),
        );
        let mut rows = Vec::new();
        for _ in 0..limit {
            let next = self
                .sources
                .iter()
                .enumerate()
                .filter_map(|(index, source)| {
                    source.rows.front().map(|(thread, _)| (index, thread))
                })
                .max_by(|(_, left), (_, right)| {
                    timestamp(left)
                        .cmp(&timestamp(right))
                        .then_with(|| left.id.cmp(&right.id))
                })
                .map(|(index, _)| index);
            let Some(index) = next else { break };
            if let Some(row) = self.sources[index].rows.pop_front() {
                rows.push(row);
            }
        }
        (rows, left && right)
    }

    pub(super) fn has_cloud_refresh_pending(&self) -> bool {
        self.cloud_refresh.is_some()
    }

    pub(super) fn restart_cloud_refresh(&mut self) {
        self.cloud_refresh = None;
    }

    pub(super) async fn next_overview_page(
        &mut self,
        handle: &AppServerRequestHandle,
        limit: usize,
        refresh_recent: bool,
    ) -> (Vec<(Thread, bool)>, bool) {
        if !matches!(handle, AppServerRequestHandle::Cloud(_)) {
            if !refresh_recent {
                let (mut rows, complete) =
                    self.next_batch(handle, limit, /*search_sort*/ None).await;
                let mut seen = HashSet::new();
                rows.retain(|(thread, _)| {
                    ThreadId::from_string(&thread.id).is_ok_and(|id| seen.insert(id))
                });
                return (rows, complete);
            }
            let mut recent = Self::default();
            // Deliver both first pages, including new rows from the less active source.
            let count = recent.sources.len() * PAGE_SIZE as usize;
            let (rows, complete) = recent.next_batch(handle, count, /*search_sort*/ None).await;
            for (saved, fresh) in self.sources.iter_mut().zip(recent.sources) {
                if fresh.cursor.is_none() && !fresh.exhausted {
                    continue; // This source failed. Keep its saved position.
                }
                // An unchanged continuation also handles ties in second-resolution timestamps.
                let overlaps = saved.sort_key == fresh.sort_key
                    && saved
                        .first_page
                        .as_ref()
                        .zip(fresh.first_page.as_ref())
                        .is_some_and(|(old, new)| {
                            new.oldest < old.newest
                                || (new.oldest == old.oldest
                                    && new.continuation.is_some()
                                    && new.continuation == old.continuation)
                        });
                if overlaps && !fresh.exhausted {
                    saved
                        .rows
                        .retain(|(thread, _)| !rows.iter().any(|(row, _)| row.id == thread.id));
                    saved.first_page = fresh.first_page;
                } else {
                    // Without overlap, the fresh cursor can reach tasks ahead of saved history.
                    *saved = fresh;
                }
            }
            return (rows, complete);
        }
        // Cloud has one source. Fetch only what we can show, even for a partial refill.
        self.sources[1].exhausted = true;
        let mut page = if refresh_recent {
            self.cloud_refresh.take().unwrap_or_default()
        } else {
            self.sources[0].clone()
        };
        page.page_size = limit as u32;
        page.sort_key = ThreadSortKey::UpdatedAt;
        if !page.fill(handle, Vec::new()).await {
            if refresh_recent {
                self.cloud_refresh = Some(SourcePage::default());
            }
            return (Vec::new(), false);
        }

        let mut rows: Vec<_> = page.rows.drain(..).collect();
        if refresh_recent && let Some((oldest, id)) = &self.cloud_frontier {
            // Stop at the last row reached by Show more. Its timestamp also
            // bounds the pass if that row has moved up or been archived.
            if !self.sources[0].exhausted {
                let boundary = rows.iter().enumerate().find_map(|(index, (thread, _))| {
                    if thread.updated_at < *oldest {
                        Some(index)
                    } else if thread.updated_at == *oldest && thread.id == *id {
                        Some(index + 1)
                    } else {
                        None
                    }
                });
                if let Some(end) = boundary {
                    rows.truncate(end);
                    page.exhausted = true;
                }
            }
            if !page.exhausted {
                self.cloud_refresh = Some(page);
            }
        } else if refresh_recent && rows.is_empty() && !page.exhausted {
            self.cloud_refresh = Some(page);
        } else {
            // The first nonempty refresh of an empty list also seeds Show more.
            if let Some((thread, _)) = rows.last() {
                self.cloud_frontier = Some((thread.updated_at, thread.id.clone()));
            }
            self.sources[0] = page;
        }
        self.fresh_cloud_page_ids = rows
            .iter()
            .filter_map(|(thread, _)| ThreadId::from_string(&thread.id).ok())
            .collect();
        (rows, true)
    }
}

impl SourcePage {
    async fn fill(
        &mut self,
        handle: &AppServerRequestHandle,
        source_kinds: Vec<ThreadSourceKind>,
    ) -> bool {
        if self.exhausted || self.rows.len() >= PAGE_SIZE as usize {
            return true;
        }
        loop {
            let result = handle
                .request_typed::<ThreadListResponse>(ClientRequest::ThreadList {
                    request_id: RequestId::String(Uuid::new_v4().to_string()),
                    params: ThreadListParams {
                        include_attached_threads: false,
                        current_account_only: true,
                        included_thread_ids: None,
                        excluded_thread_ids: None,
                        attached_to_thread_id: None,
                        originators: discovery_originators(handle),
                        cursor: self.cursor.clone(),
                        limit: Some(self.page_size),
                        sort_key: Some(self.sort_key),
                        sort_direction: None,
                        model_providers: Some(Vec::new()),
                        source_kinds: Some(source_kinds.clone()),
                        archived: Some(self.archived),
                        section_id: None,
                        project_id: None,
                        parent_thread_id: None,
                        ancestor_thread_id: None,
                        cwd: None,
                        // A populated archive index can still miss rollouts on disk.
                        use_state_db_only: !self.archived,
                        search_term: None,
                    },
                })
                .await;
            match result {
                Err(TypedRequestError::Server { source, .. })
                    if self.sort_key == ThreadSortKey::RecencyAt
                        && matches!(source.code, -32600 | -32602)
                        && source.message.contains("recency_at") =>
                {
                    self.sort_key = ThreadSortKey::UpdatedAt;
                    self.cursor = None;
                }
                Ok(page) => {
                    if page.next_cursor.is_some() && page.next_cursor == self.cursor {
                        return false;
                    }
                    if self.cursor.is_none()
                        && !matches!(handle, AppServerRequestHandle::Cloud(_))
                        && let Some((first, last)) = page.data.first().zip(page.data.last())
                    {
                        let timestamp = |row: &Thread| match self.sort_key {
                            ThreadSortKey::RecencyAt => row.recency_at.unwrap_or(row.updated_at),
                            ThreadSortKey::UpdatedAt | ThreadSortKey::SectionPosition => {
                                row.updated_at
                            }
                            ThreadSortKey::CreatedAt => row.created_at,
                        };
                        self.first_page = Some(FirstPage {
                            newest: timestamp(first),
                            oldest: timestamp(last),
                            continuation: page
                                .next_cursor
                                .clone()
                                .map(|cursor| (cursor, last.id.clone())),
                        });
                    }
                    self.exhausted = page.next_cursor.is_none();
                    self.cursor = page.next_cursor.clone();
                    self.rows.extend(
                        listed_threads(page).filter(|(thread, _)| is_overview_root(thread)),
                    );
                    return true;
                }
                Err(error) => {
                    tracing::warn!(%error, "failed to list more agent threads");
                    return false;
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) enum HistorySort {
    #[default]
    Relevance,
    Created,
    Updated,
}

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
pub(super) enum TitleMatch {
    Exact,
    Prefix,
    Contains,
    Other,
}

impl HistorySort {
    pub(super) fn order_key(
        self,
        thread: &Thread,
        query: &str,
    ) -> (TitleMatch, std::cmp::Reverse<i64>) {
        let tier = if self == Self::Relevance {
            let title = super::agents_overview_view::display_title(thread).to_lowercase();
            if title == query {
                TitleMatch::Exact
            } else if title.starts_with(query) {
                TitleMatch::Prefix
            } else if title.contains(query) {
                TitleMatch::Contains
            } else {
                TitleMatch::Other
            }
        } else {
            TitleMatch::Other
        };
        (tier, std::cmp::Reverse(self.timestamp(thread)))
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Relevance => "Relevance",
            Self::Created => "Created",
            Self::Updated => "Updated",
        }
    }

    fn sort_key(self) -> ThreadSortKey {
        match self {
            Self::Created => ThreadSortKey::CreatedAt,
            Self::Relevance | Self::Updated => ThreadSortKey::UpdatedAt,
        }
    }

    pub(super) fn timestamp(self, thread: &Thread) -> i64 {
        match self {
            Self::Created => thread.created_at,
            Self::Relevance | Self::Updated => thread.updated_at,
        }
    }
}

/// Search drains active sources before starting a separate archived pass.
/// The dashboard and Cloud history never request archived pages.
#[derive(Clone, Debug, Default)]
pub(crate) struct HistoryCursor {
    discovery: AgentsOverviewDiscovery,
    include_archived: bool,
    archived: bool,
    pins: Option<Vec<ThreadId>>,
    pub(super) refresh_pins: bool,
}

impl HistoryCursor {
    pub(super) fn has_more(&self) -> bool {
        self.refresh_pins || self.discovery.has_more() || (self.include_archived && !self.archived)
    }

    async fn next_batch(
        &mut self,
        handle: &AppServerRequestHandle,
        limit: usize,
        sort: HistorySort,
    ) -> (Vec<(Thread, bool)>, bool) {
        let start_archived =
            limit != 0 && !self.discovery.has_more() && self.include_archived && !self.archived;
        if self.refresh_pins || start_archived {
            match list_pinned_threads(handle, /*archived*/ true).await {
                Ok(pins) => {
                    self.pins = Some(
                        pins.into_iter()
                            .flatten()
                            .filter_map(|(thread, _)| ThreadId::from_string(&thread.id).ok())
                            .collect(),
                    );
                }
                Err(error) => {
                    tracing::warn!(%error, "failed to list archived pins");
                    return (Vec::new(), false);
                }
            }
            self.refresh_pins = false;
        }
        if limit == 0 {
            return (Vec::new(), true);
        }
        if start_archived {
            self.discovery = AgentsOverviewDiscovery::default();
            self.archived = true;
        }
        for source in &mut self.discovery.sources {
            source.archived = self.archived;
            source.page_size = 100;
            source.sort_key = sort.sort_key();
        }
        self.discovery.next_batch(handle, limit, Some(sort)).await
    }
}

type SearchStart = (Vec<(Thread, bool)>, bool, HistoryCursor);

#[derive(Default)]
pub(super) struct HistorySearch {
    // The backend lists history independently of the query. Share only the
    // unfiltered first batch; every consumer advances its own cursor.
    pub(super) starts:
        crate::reactive::Resources<(BackendId, HistorySort, usize, bool), SearchStart>,
    pub(super) deeper_scan: Option<tokio::time::Instant>,
    /// Identifies matches for this query across sort changes.
    pub(super) id: Uuid,
    /// Changes on every restart so a late page cannot advance a different scan.
    pub(super) scan_id: Uuid,
    /// Visible before the sort changed, but not yet encountered in the new order.
    pub(super) retained: HashSet<ThreadId>,
    /// Follow the best match during the initial fill until the user navigates.
    pub(super) initial_selection: Option<ThreadId>,
    pub(super) cursor: HistoryCursor,
    /// Notifications received after the scan started take precedence over buffered pages.
    pub(super) archive_changes: HashSet<ThreadId>,
    pub(super) changed_receipts: HashSet<ThreadId>,
    /// Requested number of matches visible under the active status filter.
    pub(super) target: usize,
    pub(super) loading: bool,
    pub(super) failed: bool,
    pub(super) task: Option<AbortOnDropHandle<()>>,
}

impl HistorySearch {
    fn invalidate_backend(&mut self, backend: BackendId) {
        self.starts.retain(|(owner, ..)| *owner != backend);
    }
}

pub(super) fn matches_query(thread: &Thread, query: &str) -> bool {
    let name = thread.name.as_deref().unwrap_or_default();
    let cwd = &thread.cwd;
    format!("{name} {} {cwd}", thread.preview)
        .to_lowercase()
        .contains(query)
        || thread.id.to_lowercase().contains(query)
        || thread
            .git_info
            .as_ref()
            .and_then(|git| git.branch.as_deref())
            .is_some_and(|branch| branch.to_lowercase().contains(query))
}

impl App {
    pub(super) fn invalidate_search_starts(&mut self, owner: Option<BackendId>) {
        let mut state = self
            .agents_overview
            .view_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(search) = &mut state.history {
            match owner {
                Some(owner) => search.invalidate_backend(owner),
                None => search.starts.clear(),
            }
        }
    }

    pub(super) fn search_agents_overview(
        &mut self,
        frames: crate::tui::FrameRequester,
        app_server: &AppServerSession,
        id: Uuid,
        limit: usize,
    ) {
        let backend_id = app_server.backend_id();
        let handle = app_server.request_handle();
        let overview = &mut self.agents_overview;
        let shared = &overview.view_state;
        let mut state = shared.lock().unwrap_or_else(PoisonError::into_inner);
        let query = state.search.to_lowercase();
        let sort = state.effective_search_sort();
        let Some(search) = state.history.as_mut().filter(|search| search.scan_id == id) else {
            return;
        };
        let first = overview.search_id != search.id;
        let mut cursor = std::mem::take(&mut search.cursor);
        if first {
            self.threads
                .overview
                .search_matches
                .retain(|id, _| self.threads.renames.contains_key(&backend_id.thread(*id)));
            self.threads.overview.archived_pins.clear();
            overview.search_id = search.id;
        }
        cursor.include_archived = app_server.thread_params_mode()
            != crate::app_server_session::ThreadParamsMode::Cloud
            && !matches!(handle, AppServerRequestHandle::Cloud(_));
        cursor.refresh_pins &= cursor.include_archived;
        let mut start = (first && limit > 0 && !cursor.refresh_pins).then(|| {
            let handle = handle.clone();
            let mut cursor = cursor.clone();
            // Relevance only changes local ranking; both orders read newest first.
            let order = if sort == HistorySort::Relevance {
                HistorySort::Updated
            } else {
                sort
            };
            search.starts.bind(
                (backend_id, order, limit, cursor.include_archived),
                frames,
                async move {
                    let (rows, ok) = cursor.next_batch(&handle, limit, sort).await;
                    Ok((rows, ok, cursor))
                },
            )
        });
        // Keep the deadline across automatic follow-up pages of a partial match.
        if first {
            search.deeper_scan =
                Some(tokio::time::Instant::now() + std::time::Duration::from_millis(180));
        }
        let deeper_scan = search.deeper_scan;
        let tx = self.app_event_tx.clone();
        search.task = Some(AbortOnDropHandle::new(tokio::spawn(async move {
            loop {
                let (mut rows, ok) = if let Some(mut binding) = start.take() {
                    match binding.ready().await {
                        Ok(batch) => {
                            let (rows, ok, next) = (*batch).clone();
                            cursor = next;
                            (rows, ok)
                        }
                        Err(_) => (Vec::new(), false),
                    }
                } else {
                    if let Some(deadline) = deeper_scan
                        && deadline > tokio::time::Instant::now()
                    {
                        tokio::time::sleep_until(deadline).await;
                    }
                    cursor.next_batch(&handle, limit, sort).await
                };
                rows.retain(|(thread, _)| matches_query(thread, &query));
                if limit != 0 && rows.is_empty() && ok && cursor.has_more() {
                    continue;
                }
                tx.send(AppEvent::AgentsOverviewSearchPage {
                    id,
                    backend_id,
                    rows,
                    cursor,
                    ok,
                });
                return;
            }
        })));
        drop(state);
        if first && !self.threads.overview.search_matches.is_empty() {
            self.repaint_agents_overview();
        }
    }

    pub(super) fn apply_agents_overview_search_page(
        &mut self,
        id: Uuid,
        backend_id: BackendId,
        mut rows: Vec<(Thread, bool)>,
        mut cursor: HistoryCursor,
        ok: bool,
    ) {
        let overview = &mut self.agents_overview;
        let mut state = overview
            .view_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let query = state.search.to_lowercase();
        let Some(search) = state.history.as_mut().filter(|s| s.scan_id == id) else {
            return;
        };
        // A notification during the request invalidates its pin order.
        cursor.refresh_pins |= search.cursor.refresh_pins;
        if let Some(pins) = cursor.pins.take()
            && !cursor.refresh_pins
        {
            self.threads.overview.archived_pins = pins;
        }
        let dashboard = &self.threads.overview;
        // Consume dashboard rows at the front of each buffer with this page.
        // They already occupy a visible slot, so they need no Show more action.
        for source in &mut cursor.discovery.sources {
            while let Some(row) = source.rows.pop_front_if(|(thread, _)| {
                ThreadId::from_string(&thread.id).is_ok_and(|id| {
                    dashboard.threads.get(&id).is_some_and(Option::is_some)
                        && cursor.archived == dashboard.archived_threads.contains(&id)
                })
            }) {
                if matches_query(&row.0, &query) {
                    rows.push(row);
                }
            }
        }
        for (thread, unread) in rows {
            let Ok(id) = ThreadId::from_string(&thread.id) else {
                continue;
            };
            let archived = self.threads.overview.archived_threads.contains(&id);
            if cursor.archived != archived && search.archive_changes.contains(&id)
                || self.threads.overview.hidden_threads.contains(&id)
                || !self.backend_registry.observe(backend_id, id)
            {
                continue;
            }
            self.threads.overview.retain_listed_startup(backend_id, id);
            if self.threads.overview.removed_threads.contains(&id) && !archived {
                continue;
            }
            search.retained.remove(&id);
            // Another process can move a match between sections without notifying this server.
            if cursor.archived != archived {
                search.invalidate_backend(backend_id);
                self.threads.overview.threads.remove(&id);
                self.threads.overview.search_matches.remove(&id);
            }
            if !self
                .threads
                .overview
                .threads
                .get(&id)
                .is_some_and(Option::is_some)
                && let std::collections::hash_map::Entry::Vacant(entry) =
                    self.threads.overview.search_matches.entry(id)
            {
                entry.insert(thread);
                if cursor.archived {
                    self.threads.overview.archived_threads.insert(id);
                } else {
                    self.threads.overview.removed_threads.remove(&id);
                    self.threads.overview.archived_threads.remove(&id);
                }
                if search.changed_receipts.contains(&id) {
                    continue;
                }
                if unread {
                    self.threads.overview.unread.insert(id);
                } else {
                    self.threads.overview.unread.remove(&id);
                }
            }
        }
        search.cursor = cursor;
        search.loading = false;
        search.failed = !ok;
        if !ok {
            search.starts.clear();
        }
        drop(state);
        self.repaint_agents_overview();
    }
}
