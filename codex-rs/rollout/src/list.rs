#![allow(warnings, clippy::all)]

use codex_utils_path as path_utils;
use memchr::memmem::Finder;
use std::cmp::Reverse;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::fmt;
use std::io;
use std::num::NonZero;
use std::ops::ControlFlow;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::LazyLock;
use time::OffsetDateTime;
use time::PrimitiveDateTime;
use time::format_description::FormatItem;
use time::format_description::well_known::Rfc3339;
use time::macros::format_description;
use uuid::Uuid;

#[path = "list_files.rs"]
mod files;
use files::collect_dirs_desc;
use files::collect_files_by_updated_at;
use files::collect_flat_files_by_updated_at;
use files::collect_flat_rollout_files;
use files::collect_rollout_day_files;

use super::ARCHIVED_SESSIONS_SUBDIR;
use super::SESSIONS_SUBDIR;
use super::compression;
use super::rollout_file_name::RolloutFileName;
use crate::RolloutItem;
use crate::protocol::EventMsg;
use crate::state_db;
use codex_file_search as file_search;
use codex_protocol::RolloutId;
use codex_protocol::SanitizedGitUrl;
use codex_protocol::ThreadId;
use codex_protocol::items::TurnItem;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::protocol::SessionMetaLine;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::ThreadHistoryMode;
use codex_protocol::protocol::user_message_preview;
use serde_json::Value;

/// Returned page of thread (thread) summaries.
#[derive(Debug, Default, PartialEq)]
pub struct ThreadsPage {
    /// Thread summaries ordered newest first.
    pub items: Vec<ThreadItem>,
    /// Opaque pagination token to resume after the last item, or `None` if end.
    pub next_cursor: Option<Cursor>,
    /// Total number of files touched while scanning this request.
    pub num_scanned_files: usize,
    /// True if a hard scan cap was hit; consider resuming with `next_cursor`.
    pub reached_scan_cap: bool,
}

/// Summary information for a thread rollout file.
#[derive(Debug, PartialEq, Default)]
pub struct ThreadItem {
    /// Originator recorded at creation, if available.
    pub originator: Option<String>,
    /// Absolute path to the rollout file.
    pub path: PathBuf,
    /// Thread ID from session metadata.
    pub thread_id: Option<ThreadId>,
    /// First user message captured for this thread, if any.
    pub first_user_message: Option<String>,
    /// Best available user-facing preview for discovery and list display.
    pub preview: Option<String>,
    /// The user-selected section in SQLite-owned metadata.
    pub section: Option<codex_state::ThreadSection>,
    /// Canonical project assignment in SQLite-owned metadata.
    pub project_id: Option<String>,
    /// Saved Daybreak choice in SQLite-owned metadata, when available.
    pub daybreak_enabled: Option<bool>,
    /// Working directory from session metadata.
    pub cwd: Option<PathBuf>,
    /// Git branch from session metadata.
    pub git_branch: Option<String>,
    /// Git commit SHA from session metadata.
    pub git_sha: Option<String>,
    /// Git origin URL from session metadata.
    pub git_origin_url: Option<SanitizedGitUrl>,
    /// Session source from session metadata.
    pub source: Option<SessionSource>,
    /// Persisted thread history contract selected when this thread was created.
    pub history_mode: ThreadHistoryMode,
    /// Parent of a persisted attached thread.
    pub attached_to_thread_id: Option<ThreadId>,
    /// Immediate control/spawn parent thread id from session metadata.
    pub parent_thread_id: Option<ThreadId>,
    /// Random unique nickname from session metadata for AgentControl-spawned sub-agents.
    pub agent_nickname: Option<String>,
    /// Role (agent_role) from session metadata for AgentControl-spawned sub-agents.
    pub agent_role: Option<String>,
    /// Model provider from session metadata.
    pub model_provider: Option<String>,
    /// Latest persisted model in SQLite-owned metadata, when available.
    pub model: Option<String>,
    /// Latest persisted reasoning effort in SQLite-owned metadata, when available.
    pub reasoning_effort: Option<ReasoningEffort>,
    /// CLI version from session metadata.
    pub cli_version: Option<String>,
    /// RFC3339 timestamp string for when the session was created, if available.
    /// created_at comes from the filename timestamp with second precision.
    pub created_at: Option<String>,
    /// RFC3339 timestamp string for the most recent update (from file mtime).
    pub updated_at: Option<String>,
    /// RFC3339 timestamp string used for product recency ordering.
    pub recency_at: Option<String>,
}

#[allow(dead_code)]
#[deprecated(note = "use ThreadItem")]
pub type ConversationItem = ThreadItem;
#[allow(dead_code)]
#[deprecated(note = "use ThreadsPage")]
pub type ConversationsPage = ThreadsPage;

#[derive(Default)]
struct HeadTailSummary {
    originator: Option<String>,
    saw_session_meta: bool,
    has_fork_history: bool,
    attached_to_thread_id: Option<ThreadId>,
    thread_id: Option<ThreadId>,
    first_user_message: Option<String>,
    preview: Option<String>,
    cwd: Option<PathBuf>,
    git_branch: Option<String>,
    git_sha: Option<String>,
    git_origin_url: Option<SanitizedGitUrl>,
    source: Option<SessionSource>,
    history_mode: ThreadHistoryMode,
    parent_thread_id: Option<ThreadId>,
    agent_nickname: Option<String>,
    agent_role: Option<String>,
    model_provider: Option<String>,
    cli_version: Option<String>,
    created_at: Option<String>,
    updated_at: Option<String>,
}

/// Hard cap to bound worst‑case work per request.
const MAX_SCAN_FILES: usize = 10000;
const HEAD_RECORD_LIMIT: usize = 10;
const USER_EVENT_SCAN_LIMIT: usize = 200;

// A Unicode escape can spell part of the event tag. Either marker requires a full decode.
static EVENT_MSG_MARKERS: LazyLock<[Finder<'static>; 2]> =
    LazyLock::new(|| [Finder::new(br#""event_msg""#), Finder::new(br"\u")]);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThreadSortKey {
    CreatedAt,
    UpdatedAt,
    RecencyAt,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortDirection {
    Asc,
    Desc,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThreadListLayout {
    NestedByDate,
    Flat,
}

#[derive(Clone, Copy)]
pub struct ThreadListConfig<'a> {
    pub allowed_sources: &'a [SessionSource],
    pub model_providers: Option<&'a [String]>,
    pub cwd_filters: Option<&'a [PathBuf]>,
    pub default_provider: &'a str,
    pub layout: ThreadListLayout,
    pub include_attached_threads: bool,
}

/// Pagination cursor identifying the last item in a page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cursor {
    ts: OffsetDateTime,
    id: Option<ThreadId>,
}

impl Cursor {
    pub(crate) fn with_thread_id(ts: OffsetDateTime, id: ThreadId) -> Self {
        Self { ts, id: Some(id) }
    }

    pub(crate) fn timestamp(&self) -> OffsetDateTime {
        self.ts
    }

    pub(crate) fn thread_id(&self) -> Option<ThreadId> {
        self.id
    }
}

/// Resume the descending file scan after the previous row. A legacy cursor
/// without a thread ID skips every file at its timestamp.
struct AnchorState {
    ts: OffsetDateTime,
    id: Option<Uuid>,
    passed: bool,
}

impl AnchorState {
    fn new(anchor: Option<Cursor>) -> Self {
        match anchor {
            Some(cursor) => Self {
                ts: cursor.ts,
                id: cursor
                    .id
                    .and_then(|id| Uuid::parse_str(&id.to_string()).ok()),
                passed: false,
            },
            None => Self {
                ts: OffsetDateTime::UNIX_EPOCH,
                id: None,
                passed: true,
            },
        }
    }

    fn should_skip(&mut self, ts: OffsetDateTime, id: Uuid) -> bool {
        if self.passed {
            return false;
        }
        if ts < self.ts || (ts == self.ts && self.id.is_some_and(|anchor| id < anchor)) {
            self.passed = true;
            false
        } else {
            true
        }
    }
}

/// Visitor interface to customize behavior when visiting each rollout file
/// in `walk_rollout_files`.
///
/// We need to apply different logic if we're ultimately going to be returning
/// threads ordered by created_at or updated_at.
trait RolloutFileVisitor {
    fn visit(
        &mut self,
        ts: OffsetDateTime,
        id: Uuid,
        path: PathBuf,
        scanned: usize,
    ) -> impl std::future::Future<Output = ControlFlow<()>> + Send;
}

/// Collects thread items during directory traversal in created_at order,
/// applying pagination and filters inline.
struct FilesByCreatedAtVisitor<'a> {
    items: &'a mut Vec<ThreadItem>,
    page_size: usize,
    anchor_state: AnchorState,
    more_matches_available: bool,
    filters: Arc<SummaryFilters>,
}

impl RolloutFileVisitor for FilesByCreatedAtVisitor<'_> {
    async fn visit(
        &mut self,
        ts: OffsetDateTime,
        id: Uuid,
        path: PathBuf,
        scanned: usize,
    ) -> ControlFlow<()> {
        if scanned >= MAX_SCAN_FILES && self.items.len() >= self.page_size {
            self.more_matches_available = true;
            return ControlFlow::Break(());
        }
        if self.anchor_state.should_skip(ts, id) {
            return ControlFlow::Continue(());
        }
        if self.items.len() == self.page_size {
            self.more_matches_available = true;
            return ControlFlow::Break(());
        }
        let updated_at = file_modified_time(&path)
            .await
            .unwrap_or(None)
            .and_then(format_rfc3339);
        if let Some(item) = build_thread_item(
            path,
            Arc::clone(&self.filters),
            updated_at,
            PreviewFilter::RequirePreview,
        )
        .await
        {
            self.items.push(item);
        }
        ControlFlow::Continue(())
    }
}

impl serde::Serialize for Cursor {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let ts_str = self
            .ts
            .format(&Rfc3339)
            .map_err(|e| serde::ser::Error::custom(format!("format error: {e}")))?;
        match self.id {
            Some(id) => serializer.serialize_str(&format!("{ts_str}|{id}")),
            None => serializer.serialize_str(&ts_str),
        }
    }
}

impl<'de> serde::Deserialize<'de> for Cursor {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        parse_cursor(&s).ok_or_else(|| serde::de::Error::custom("invalid cursor"))
    }
}

impl From<codex_state::Anchor> for Cursor {
    fn from(anchor: codex_state::Anchor) -> Self {
        let ts = anchor
            .ts
            .timestamp_nanos_opt()
            .and_then(|nanos| OffsetDateTime::from_unix_timestamp_nanos(nanos as i128).ok())
            .unwrap_or(OffsetDateTime::UNIX_EPOCH);
        Self { ts, id: anchor.id }
    }
}

/// Retrieve recorded thread file paths with token pagination. The returned `next_cursor`
/// can be supplied on the next call to resume after the last returned item, resilient to
/// concurrent new sessions being appended. Ordering is stable by the requested sort key
/// (timestamp desc).
pub async fn get_threads(
    codex_home: &Path,
    page_size: usize,
    cursor: Option<&Cursor>,
    sort_key: ThreadSortKey,
    allowed_sources: &[SessionSource],
    model_providers: Option<&[String]>,
    cwd_filters: Option<&[PathBuf]>,
    default_provider: &str,
) -> io::Result<ThreadsPage> {
    let root = codex_home.join(SESSIONS_SUBDIR);
    get_threads_in_root(
        root,
        page_size,
        cursor,
        sort_key,
        ThreadListConfig {
            allowed_sources,
            model_providers,
            cwd_filters,
            default_provider,
            layout: ThreadListLayout::NestedByDate,
            include_attached_threads: false,
        },
    )
    .await
}

pub async fn get_threads_in_root(
    root: PathBuf,
    page_size: usize,
    cursor: Option<&Cursor>,
    sort_key: ThreadSortKey,
    config: ThreadListConfig<'_>,
) -> io::Result<ThreadsPage> {
    if !root.exists() {
        return Ok(ThreadsPage {
            items: Vec::new(),
            next_cursor: None,
            num_scanned_files: 0,
            reached_scan_cap: false,
        });
    }

    let anchor = cursor.cloned();

    let filters = Arc::new(SummaryFilters {
        allowed_sources: config.allowed_sources.to_vec(),
        provider_matcher: config
            .model_providers
            .and_then(|providers| ProviderMatcher::new(providers, config.default_provider)),
        cwd_filters: config.cwd_filters.map(<[PathBuf]>::to_vec),
        include_attached_threads: config.include_attached_threads,
    });

    let result = match config.layout {
        ThreadListLayout::NestedByDate => {
            traverse_directories_for_paths(root.clone(), page_size, anchor, sort_key, filters)
                .await?
        }
        ThreadListLayout::Flat => {
            traverse_flat_paths(root.clone(), page_size, anchor, sort_key, filters).await?
        }
    };
    Ok(result)
}

/// Load thread file paths from disk using directory traversal.
///
/// Directory layout: `~/.codex/sessions/YYYY/MM/DD/rollout-YYYY-MM-DDThh-mm-ss-<uuid>.jsonl`
/// Returned newest (based on sort key) first.
async fn traverse_directories_for_paths(
    root: PathBuf,
    page_size: usize,
    anchor: Option<Cursor>,
    sort_key: ThreadSortKey,
    filters: Arc<SummaryFilters>,
) -> io::Result<ThreadsPage> {
    match sort_key {
        ThreadSortKey::CreatedAt => {
            traverse_directories_for_paths_created(root, page_size, anchor, filters).await
        }
        ThreadSortKey::UpdatedAt | ThreadSortKey::RecencyAt => {
            traverse_directories_for_paths_updated(root, page_size, anchor, filters).await
        }
    }
}

async fn traverse_flat_paths(
    root: PathBuf,
    page_size: usize,
    anchor: Option<Cursor>,
    sort_key: ThreadSortKey,
    filters: Arc<SummaryFilters>,
) -> io::Result<ThreadsPage> {
    match sort_key {
        ThreadSortKey::CreatedAt => {
            traverse_flat_paths_created(root, page_size, anchor, filters).await
        }
        ThreadSortKey::UpdatedAt | ThreadSortKey::RecencyAt => {
            traverse_flat_paths_updated(root, page_size, anchor, filters).await
        }
    }
}

/// Walk the rollout directory tree in reverse chronological order and
/// collect items until the page fills or the scan cap is hit.
///
/// Ordering comes from directory/filename sorting, so created_at is derived
/// from the filename timestamp. Pagination is handled by the anchor cursor
/// so we resume strictly after the last returned `(ts, id)` pair.
async fn traverse_directories_for_paths_created(
    root: PathBuf,
    page_size: usize,
    anchor: Option<Cursor>,
    filters: Arc<SummaryFilters>,
) -> io::Result<ThreadsPage> {
    let mut items: Vec<ThreadItem> = Vec::with_capacity(page_size);
    let mut scanned_files = 0usize;
    let mut more_matches_available = false;
    let mut visitor = FilesByCreatedAtVisitor {
        items: &mut items,
        page_size,
        anchor_state: AnchorState::new(anchor),
        more_matches_available,
        filters,
    };
    walk_rollout_files(&root, &mut scanned_files, &mut visitor).await?;
    more_matches_available = visitor.more_matches_available;

    let reached_scan_cap = scanned_files >= MAX_SCAN_FILES;
    if reached_scan_cap && !items.is_empty() {
        more_matches_available = true;
    }

    let next = if more_matches_available {
        items
            .last()
            .and_then(|item| item.filesystem_cursor(ThreadSortKey::CreatedAt))
    } else {
        None
    };
    Ok(ThreadsPage {
        items,
        next_cursor: next,
        num_scanned_files: scanned_files,
        reached_scan_cap,
    })
}

/// Walk the rollout directory tree to collect files by updated_at, then sort by
/// file mtime (updated_at) and apply pagination/filtering in that order.
///
/// Because updated_at is not encoded in filenames, this path must scan all
/// files up to the scan cap, then sort and filter by the anchor cursor.
///
/// NOTE: This can be optimized in the future if we store additional state on disk
/// to cache updated_at timestamps.
async fn traverse_directories_for_paths_updated(
    root: PathBuf,
    page_size: usize,
    anchor: Option<Cursor>,
    filters: Arc<SummaryFilters>,
) -> io::Result<ThreadsPage> {
    let mut items: Vec<ThreadItem> = Vec::with_capacity(page_size);
    let mut scanned_files = 0usize;
    let mut anchor_state = AnchorState::new(anchor);
    let mut more_matches_available = false;

    let mut candidates = collect_files_by_updated_at(&root, &mut scanned_files).await?;
    candidates.sort_by_key(|candidate| {
        let ts = candidate.updated_at.unwrap_or(OffsetDateTime::UNIX_EPOCH);
        (Reverse(ts), Reverse(candidate.id))
    });

    for candidate in candidates.into_iter() {
        let ts = candidate.updated_at.unwrap_or(OffsetDateTime::UNIX_EPOCH);
        if anchor_state.should_skip(ts, candidate.id) {
            continue;
        }
        if items.len() == page_size {
            more_matches_available = true;
            break;
        }

        let updated_at_fallback = format_rfc3339(ts);
        if let Some(item) = build_thread_item(
            candidate.path,
            Arc::clone(&filters),
            updated_at_fallback,
            PreviewFilter::RequirePreview,
        )
        .await
        {
            items.push(item);
        }
    }

    let reached_scan_cap = scanned_files >= MAX_SCAN_FILES;
    if reached_scan_cap && !items.is_empty() {
        more_matches_available = true;
    }

    let next = if more_matches_available {
        items
            .last()
            .and_then(|item| item.filesystem_cursor(ThreadSortKey::UpdatedAt))
    } else {
        None
    };
    Ok(ThreadsPage {
        items,
        next_cursor: next,
        num_scanned_files: scanned_files,
        reached_scan_cap,
    })
}

async fn traverse_flat_paths_created(
    root: PathBuf,
    page_size: usize,
    anchor: Option<Cursor>,
    filters: Arc<SummaryFilters>,
) -> io::Result<ThreadsPage> {
    let mut items: Vec<ThreadItem> = Vec::with_capacity(page_size);
    let mut scanned_files = 0usize;
    let mut anchor_state = AnchorState::new(anchor);
    let mut more_matches_available = false;

    let files = collect_flat_rollout_files(&root, &mut scanned_files).await?;
    for (ts, id, path) in files.into_iter() {
        if anchor_state.should_skip(ts, id) {
            continue;
        }
        if items.len() == page_size {
            more_matches_available = true;
            break;
        }
        let updated_at = file_modified_time(&path)
            .await
            .unwrap_or(None)
            .and_then(format_rfc3339);
        if let Some(item) = build_thread_item(
            path,
            Arc::clone(&filters),
            updated_at,
            PreviewFilter::IncludeEmpty,
        )
        .await
        {
            items.push(item);
        }
    }

    let reached_scan_cap = scanned_files >= MAX_SCAN_FILES;
    if reached_scan_cap && !items.is_empty() {
        more_matches_available = true;
    }

    let next = if more_matches_available {
        items
            .last()
            .and_then(|item| item.filesystem_cursor(ThreadSortKey::CreatedAt))
    } else {
        None
    };
    Ok(ThreadsPage {
        items,
        next_cursor: next,
        num_scanned_files: scanned_files,
        reached_scan_cap,
    })
}

async fn traverse_flat_paths_updated(
    root: PathBuf,
    page_size: usize,
    anchor: Option<Cursor>,
    filters: Arc<SummaryFilters>,
) -> io::Result<ThreadsPage> {
    let mut items: Vec<ThreadItem> = Vec::with_capacity(page_size);
    let mut scanned_files = 0usize;
    let mut anchor_state = AnchorState::new(anchor);
    let mut more_matches_available = false;

    let mut candidates = collect_flat_files_by_updated_at(&root, &mut scanned_files).await?;
    candidates.sort_by_key(|candidate| {
        let ts = candidate.updated_at.unwrap_or(OffsetDateTime::UNIX_EPOCH);
        (Reverse(ts), Reverse(candidate.id))
    });

    for candidate in candidates.into_iter() {
        let ts = candidate.updated_at.unwrap_or(OffsetDateTime::UNIX_EPOCH);
        if anchor_state.should_skip(ts, candidate.id) {
            continue;
        }
        if items.len() == page_size {
            more_matches_available = true;
            break;
        }

        let updated_at_fallback = format_rfc3339(ts);
        if let Some(item) = build_thread_item(
            candidate.path,
            Arc::clone(&filters),
            updated_at_fallback,
            PreviewFilter::IncludeEmpty,
        )
        .await
        {
            items.push(item);
        }
    }

    let reached_scan_cap = scanned_files >= MAX_SCAN_FILES;
    if reached_scan_cap && !items.is_empty() {
        more_matches_available = true;
    }

    let next = if more_matches_available {
        items
            .last()
            .and_then(|item| item.filesystem_cursor(ThreadSortKey::UpdatedAt))
    } else {
        None
    };
    Ok(ThreadsPage {
        items,
        next_cursor: next,
        num_scanned_files: scanned_files,
        reached_scan_cap,
    })
}

/// Pagination cursor token format: an RFC3339 timestamp with an optional thread ID tie-breaker.
pub fn parse_cursor(token: &str) -> Option<Cursor> {
    let (timestamp, id) = match token.rsplit_once('|') {
        Some((timestamp, id)) => (timestamp, Some(ThreadId::from_string(id).ok()?)),
        None => (token, None),
    };

    let ts = OffsetDateTime::parse(timestamp, &Rfc3339)
        .ok()
        .or_else(|| {
            let format: &[FormatItem] =
                format_description!("[year]-[month]-[day]T[hour]-[minute]-[second]");
            PrimitiveDateTime::parse(timestamp, format)
                .ok()
                .map(PrimitiveDateTime::assume_utc)
        })?;

    Some(Cursor { ts, id })
}

impl ThreadItem {
    pub(crate) fn filesystem_sort_key(
        &self,
        sort_key: ThreadSortKey,
    ) -> Option<(OffsetDateTime, Uuid)> {
        let (created_at, id) =
            parse_timestamp_uuid_from_filename(self.path.file_name()?.to_str()?)?;
        let timestamp = match sort_key {
            ThreadSortKey::CreatedAt => created_at,
            ThreadSortKey::UpdatedAt => {
                let updated_at = self.updated_at.as_deref().or(self.created_at.as_deref())?;
                OffsetDateTime::parse(updated_at, &Rfc3339).ok()?
            }
            ThreadSortKey::RecencyAt => {
                let recency_at = self
                    .recency_at
                    .as_deref()
                    .or(self.updated_at.as_deref())
                    .or(self.created_at.as_deref())?;
                OffsetDateTime::parse(recency_at, &Rfc3339).ok()?
            }
        };
        Some((timestamp, id))
    }

    /// Cursor for this row in a filesystem listing, where creation order uses the rollout filename.
    pub fn filesystem_cursor(&self, sort_key: ThreadSortKey) -> Option<Cursor> {
        let (timestamp, id) = self.filesystem_sort_key(sort_key)?;
        Some(Cursor::with_thread_id(
            timestamp,
            ThreadId::from_u128(id.as_u128()),
        ))
    }
}

enum PreviewFilter {
    RequirePreview,
    IncludeEmpty,
}

async fn build_thread_item(
    path: PathBuf,
    filters: Arc<SummaryFilters>,
    updated_at: Option<String>,
    preview_filter: PreviewFilter,
) -> Option<ThreadItem> {
    let summary =
        compression::read_rollout_lines(&path, move |lines| read_head_summary(lines, &filters))
            .await
            .ok()??;
    if summary.saw_session_meta
        && (matches!(preview_filter, PreviewFilter::IncludeEmpty)
            || summary.preview.is_some()
            || summary.has_fork_history
            || summary.attached_to_thread_id.is_some())
    {
        let HeadTailSummary {
            originator,
            thread_id,
            first_user_message,
            preview,
            cwd,
            git_branch,
            git_sha,
            git_origin_url,
            source,
            history_mode,
            parent_thread_id,
            agent_nickname,
            agent_role,
            model_provider,
            cli_version,
            created_at,
            updated_at: mut summary_updated_at,
            ..
        } = summary;
        if summary_updated_at.is_none() {
            summary_updated_at = updated_at.or_else(|| created_at.clone());
        }
        return Some(ThreadItem {
            originator,
            path,
            thread_id,
            attached_to_thread_id: summary.attached_to_thread_id,
            first_user_message,
            preview,
            section: None,
            project_id: None,
            daybreak_enabled: None,
            cwd,
            git_branch,
            git_sha,
            git_origin_url,
            source,
            history_mode,
            parent_thread_id,
            agent_nickname,
            agent_role,
            model_provider,
            model: None,
            reasoning_effort: None,
            cli_version,
            created_at,
            recency_at: summary_updated_at.clone(),
            updated_at: summary_updated_at,
        });
    }
    None
}

/// Read a single rollout file into the same summary item shape used by thread listing.
///
/// This is for callers that already resolved a rollout path and need the same
/// metadata/preview extraction as list operations without scanning the whole
/// sessions tree.
pub async fn read_thread_item_from_rollout(path: PathBuf) -> Option<ThreadItem> {
    build_thread_item(
        path,
        Arc::new(SummaryFilters {
            allowed_sources: Vec::new(),
            provider_matcher: None,
            cwd_filters: None,
            include_attached_threads: true,
        }),
        /*updated_at*/ None,
        PreviewFilter::RequirePreview,
    )
    .await
}

pub(crate) fn parse_timestamp_uuid_from_filename(name: &str) -> Option<(OffsetDateTime, Uuid)> {
    let file_name = RolloutFileName::parse(name)?;
    let thread_id = Uuid::parse_str(&file_name.thread_id().to_string()).ok()?;
    Some((file_name.timestamp(), thread_id))
}

struct ThreadCandidate {
    path: PathBuf,
    id: Uuid,
    updated_at: Option<OffsetDateTime>,
}

async fn walk_rollout_files(
    root: &Path,
    scanned_files: &mut usize,
    visitor: &mut impl RolloutFileVisitor,
) -> io::Result<()> {
    let year_dirs = collect_dirs_desc(root, |s| s.parse::<u16>().ok()).await?;

    'outer: for (_year, year_path) in year_dirs.iter() {
        if *scanned_files >= MAX_SCAN_FILES {
            break;
        }
        let month_dirs = collect_dirs_desc(year_path, |s| s.parse::<u8>().ok()).await?;
        for (_month, month_path) in month_dirs.iter() {
            if *scanned_files >= MAX_SCAN_FILES {
                break 'outer;
            }
            let day_dirs = collect_dirs_desc(month_path, |s| s.parse::<u8>().ok()).await?;
            for (_day, day_path) in day_dirs.iter() {
                if *scanned_files >= MAX_SCAN_FILES {
                    break 'outer;
                }
                let day_files = collect_rollout_day_files(day_path).await?;
                for (ts, id, path) in day_files.into_iter() {
                    *scanned_files += 1;
                    if *scanned_files > MAX_SCAN_FILES {
                        break 'outer;
                    }
                    if let ControlFlow::Break(()) =
                        visitor.visit(ts, id, path, *scanned_files).await
                    {
                        break 'outer;
                    }
                }
            }
        }
    }

    Ok(())
}

struct ProviderMatcher {
    filters: Vec<String>,
    matches_default_provider: bool,
}

impl ProviderMatcher {
    fn new(filters: &[String], default_provider: &str) -> Option<Self> {
        if filters.is_empty() {
            return None;
        }

        let matches_default_provider = filters.iter().any(|provider| provider == default_provider);
        Some(Self {
            filters: filters.to_vec(),
            matches_default_provider,
        })
    }

    fn matches(&self, session_provider: Option<&str>) -> bool {
        match session_provider {
            Some(provider) => self.filters.iter().any(|candidate| candidate == provider),
            None => self.matches_default_provider,
        }
    }
}

struct SummaryFilters {
    allowed_sources: Vec<SessionSource>,
    provider_matcher: Option<ProviderMatcher>,
    cwd_filters: Option<Vec<PathBuf>>,
    include_attached_threads: bool,
}

impl SummaryFilters {
    /// Filters only the rollout's first session metadata; copied fork metadata cannot override it.
    fn matches(&self, summary: &HeadTailSummary) -> bool {
        (self.include_attached_threads || summary.attached_to_thread_id.is_none())
            && (self.allowed_sources.is_empty()
                || summary
                    .source
                    .as_ref()
                    .is_some_and(|source| self.allowed_sources.contains(source)))
            && self
                .provider_matcher
                .as_ref()
                .is_none_or(|matcher| matcher.matches(summary.model_provider.as_deref()))
            && self.cwd_filters.as_deref().is_none_or(|filters| {
                summary
                    .cwd
                    .as_ref()
                    .is_some_and(|cwd| matches_cwd_filters(cwd, filters))
            })
    }
}

/// Match a thread-list working directory against the requested project roots.
pub fn matches_cwd_filters(cwd: &Path, filters: &[PathBuf]) -> bool {
    // An exact match later in the list saves resolving all the earlier roots.
    if filters.len() > 1
        && filters
            .iter()
            .any(|root| root.as_os_str() == cwd.as_os_str())
    {
        return true;
    }
    filters
        .iter()
        .any(|root| path_utils::paths_match_after_normalization(cwd, root))
}

fn read_head_summary(
    lines: &mut dyn Iterator<Item = io::Result<String>>,
    filters: &SummaryFilters,
) -> io::Result<Option<HeadTailSummary>> {
    let mut summary = HeadTailSummary::default();
    let mut lines_scanned = 0usize;
    let event_msg_markers = LazyLock::force(&EVENT_MSG_MARKERS);

    while lines_scanned < HEAD_RECORD_LIMIT
        || (summary.saw_session_meta
            && (summary.preview.is_none() || summary.first_user_message.is_none())
            && lines_scanned < HEAD_RECORD_LIMIT + USER_EVENT_SCAN_LIMIT)
    {
        let Some(line) = lines.next().transpose()? else {
            break;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        lines_scanned += 1;

        // After the first session header, only events can change the summary.
        if summary.saw_session_meta
            && !event_msg_markers
                .iter()
                .any(|marker| marker.find(trimmed.as_bytes()).is_some())
        {
            continue;
        }

        let parsed = crate::parse_rollout_line(trimmed);
        let rollout_line = match parsed {
            Ok(rollout_line) => rollout_line,
            Err(_) => {
                if !summary.saw_session_meta
                    && let Ok(value) = serde_json::from_str::<Value>(trimmed)
                {
                    // The first SessionMeta belongs to this rollout. Later SessionMeta lines can
                    // be copied from fork history, so only an unknown mode before the first parsed
                    // SessionMeta should make this thread unreadable.
                    crate::recorder::reject_unknown_thread_history_mode(&value)?;
                }
                continue;
            }
        };

        match rollout_line.item {
            RolloutItem::SessionMeta(session_meta_line) => {
                if !summary.saw_session_meta {
                    summary.originator = (!session_meta_line.meta.originator.is_empty())
                        .then(|| session_meta_line.meta.originator.clone());
                    summary.source = Some(session_meta_line.meta.source.clone());
                    summary.attached_to_thread_id = session_meta_line
                        .meta
                        .forked_from_id
                        .filter(|_| session_meta_line.meta.attached_thread);
                    // A reference-backed fork can have a stored preview before its first local message.
                    summary.has_fork_history = session_meta_line.meta.forked_from_id.is_some()
                        && session_meta_line
                            .meta
                            .history_base
                            .is_some_and(|base| base.end_ordinal_exclusive > 0)
                        && !session_meta_line.meta.source.is_non_root_agent();
                    summary.history_mode = session_meta_line.meta.history_mode;
                    summary.parent_thread_id = session_meta_line.meta.parent_thread_id;
                    summary.agent_nickname = session_meta_line.meta.agent_nickname.clone();
                    summary.agent_role = session_meta_line.meta.agent_role.clone();
                    summary.model_provider = session_meta_line.meta.model_provider.clone();
                    summary.thread_id = Some(session_meta_line.meta.id);
                    summary.cwd = Some(session_meta_line.meta.cwd.clone());
                    summary.git_branch = session_meta_line
                        .git
                        .as_ref()
                        .and_then(|git| git.branch.clone());
                    summary.git_sha = session_meta_line
                        .git
                        .as_ref()
                        .and_then(|git| git.commit_hash.as_ref().map(|sha| sha.0.clone()));
                    summary.git_origin_url = session_meta_line
                        .git
                        .as_ref()
                        .and_then(|git| git.repository_url.clone());
                    summary.cli_version = Some(session_meta_line.meta.cli_version);
                    summary.created_at = Some(session_meta_line.meta.timestamp.clone());
                    summary.saw_session_meta = true;
                    if !filters.matches(&summary) {
                        return Ok(None);
                    }

                    if codex_state::is_guardian_review_source(&session_meta_line.meta.source) {
                        // The synthetic prompt is not needed for the thread summary.
                        summary.preview = Some(codex_state::GUARDIAN_THREAD_PREVIEW.to_string());
                        break;
                    }
                }
            }
            RolloutItem::ResponseItem(_) | RolloutItem::InterAgentCommunication(_) => {
                summary
                    .created_at
                    .get_or_insert_with(|| rollout_line.timestamp.clone());
            }
            RolloutItem::InterAgentCommunicationMetadata { .. } => {}
            RolloutItem::TurnContext(_) => {
                // Not included in `head`; skip.
            }
            RolloutItem::TokenUsageRecord(_) => {
                // Not included in `head`; skip.
            }
            RolloutItem::RetainedContext(_)
            | RolloutItem::WorldState(_)
            | RolloutItem::DynamicToolsUpdated { .. }
            | RolloutItem::SecurityRiskScore(_) => {
                // Not included in `head`; skip.
            }
            RolloutItem::RealtimeItem(_) => {
                // Realtime presentation does not affect model-visible thread summaries.
            }
            RolloutItem::Compacted(_) => {
                // Not included in `head`; skip.
            }
            RolloutItem::EventMsg { event: ev, .. } => {
                if let Some(preview) = event_msg_preview(&ev) {
                    // Legacy rollouts persist UserMessage while paginated rollouts persist
                    // ItemCompleted(UserMessage), so summaries must recognize both formats.
                    let is_user_message = match &ev {
                        EventMsg::UserMessage(_) => true,
                        EventMsg::ItemCompleted(event) => {
                            matches!(event.item, TurnItem::UserMessage(_))
                        }
                        _ => false,
                    };
                    if summary.preview.is_none() {
                        summary.preview = Some(preview.clone());
                    }
                    if is_user_message && summary.first_user_message.is_none() {
                        summary.first_user_message = Some(preview);
                    }
                }
            }
        }

        if summary.saw_session_meta
            && summary.preview.is_some()
            && summary.first_user_message.is_some()
        {
            break;
        }
    }

    Ok(Some(summary))
}

/// Read up to `HEAD_RECORD_LIMIT` records from the start of the rollout file at `path`.
/// This should be enough to produce a summary including the session meta line.
pub async fn read_head_for_summary(path: &Path) -> io::Result<Vec<serde_json::Value>> {
    let mut lines = compression::open_rollout_line_reader(path).await?;
    let mut head = Vec::new();

    while head.len() < HEAD_RECORD_LIMIT {
        let Some(line) = lines.next_line().await? else {
            break;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(rollout_line) = crate::parse_rollout_line(trimmed) {
            match rollout_line.item {
                RolloutItem::SessionMeta(session_meta_line) => {
                    if let Ok(value) = serde_json::to_value(session_meta_line) {
                        head.push(value);
                    }
                }
                RolloutItem::ResponseItem(item) => {
                    if let Ok(value) = serde_json::to_value(&item.item) {
                        head.push(value);
                    }
                }
                RolloutItem::InterAgentCommunication(communication) => {
                    if let Ok(value) = serde_json::to_value(communication.to_model_input_item()) {
                        head.push(value);
                    }
                }
                RolloutItem::InterAgentCommunicationMetadata { .. }
                | RolloutItem::Compacted(_)
                | RolloutItem::TurnContext(_)
                | RolloutItem::TokenUsageRecord(_)
                | RolloutItem::WorldState(_)
                | RolloutItem::RealtimeItem(_)
                | RolloutItem::RetainedContext(_)
                | RolloutItem::DynamicToolsUpdated { .. }
                | RolloutItem::SecurityRiskScore(_)
                | RolloutItem::EventMsg { .. } => {}
            }
        }
    }

    Ok(head)
}

fn event_msg_preview(event: &EventMsg) -> Option<String> {
    match event {
        EventMsg::UserMessage(user) => user_message_preview(user),
        EventMsg::ItemCompleted(event) => match &event.item {
            TurnItem::UserMessage(user) => {
                user_message_preview(&user.as_legacy_user_message_event())
            }
            TurnItem::FunctionCallOutput(output) => codex_state::delivered_prompt_preview(output),
            _ => None,
        },
        EventMsg::ThreadGoalUpdated(event) => {
            let objective = event.goal.objective.trim();
            (!objective.is_empty()).then(|| objective.to_string())
        }
        _ => None,
    }
}

/// A bounded diagnostic reason that preserves the original I/O error and redacts debug output.
pub(crate) struct MetadataReadError {
    pub(crate) reason: &'static str,
    error: io::Error,
}

impl fmt::Debug for MetadataReadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("MetadataReadError")
            .field("reason", &self.reason)
            .finish_non_exhaustive()
    }
}

impl fmt::Display for MetadataReadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.error.fmt(formatter)
    }
}

impl std::error::Error for MetadataReadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}

/// Read the SessionMetaLine from the head of a rollout file for reuse by
/// callers that need the session metadata (e.g. to derive a cwd for config).
pub async fn read_session_meta_line(path: &Path) -> io::Result<SessionMetaLine> {
    let lines = compression::open_rollout_line_reader(path).await?;
    read_session_meta_from_lines(path, lines).await
}

/// Reads the session header using the supplied rollout reader and its decoded-byte limit.
pub async fn read_session_meta_from_lines(
    path: &Path,
    mut lines: compression::RolloutLineReader,
) -> io::Result<SessionMetaLine> {
    while let Some(line) = lines.next_line().await? {
        if let Some(header) = session_meta_from_head_line(path, &line)? {
            return Ok(header);
        }
    }
    Err(missing_session_meta(path))
}

/// Reads the original session header from an already-frozen, decoded rollout prefix.
pub fn read_session_meta_from_bytes(path: &Path, bytes: &[u8]) -> io::Result<SessionMetaLine> {
    for line in bytes.split(|byte| *byte == b'\n') {
        let line = std::str::from_utf8(line)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        if let Some(header) = session_meta_from_head_line(path, line)? {
            return Ok(header);
        }
    }
    Err(missing_session_meta(path))
}

fn session_meta_from_head_line(path: &Path, line: &str) -> io::Result<Option<SessionMetaLine>> {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
        return Ok(None);
    };
    crate::recorder::reject_unknown_thread_history_mode(&value).map_err(|error| {
        io::Error::new(
            error.kind(),
            MetadataReadError {
                reason: "invalid_history_mode",
                error,
            },
        )
    })?;
    let Ok(mut line) = crate::decode_rollout_line(value) else {
        return Ok(None);
    };
    if let RolloutItem::SessionMeta(header) = line.item {
        return Ok(Some(*header));
    }
    let before_header = || {
        io::Error::other(format!(
            "rollout at {} does not start with session metadata",
            path.display()
        ))
    };
    if matches!(
        line.item,
        RolloutItem::ResponseItem(_) | RolloutItem::InterAgentCommunication(_)
    ) {
        return Err(io::Error::other(MetadataReadError {
            reason: "response_before_metadata",
            error: before_header(),
        }));
    }
    if !crate::rollout_image_references(std::slice::from_mut(&mut line.item)).is_empty() {
        return Err(before_header());
    }
    Ok(None)
}

fn missing_session_meta(path: &Path) -> io::Error {
    io::Error::other(MetadataReadError {
        reason: "missing_metadata",
        error: io::Error::other(format!("rollout at {} is empty", path.display())),
    })
}

async fn file_modified_time(path: &Path) -> io::Result<Option<OffsetDateTime>> {
    Ok(compression::file_modified_time(path)
        .await?
        .and_then(truncate_to_millis))
}

fn format_rfc3339(dt: OffsetDateTime) -> Option<String> {
    dt.format(&Rfc3339).ok()
}

fn truncate_to_millis(dt: OffsetDateTime) -> Option<OffsetDateTime> {
    let millis_nanos = (dt.nanosecond() / 1_000_000) * 1_000_000;
    dt.replace_nanosecond(millis_nanos).ok()
}

async fn find_thread_path_by_id_str_in_subdir(
    codex_home: &Path,
    subdir: &str,
    id_str: &str,
    state_db_ctx: Option<&codex_state::StateRuntime>,
) -> io::Result<Option<PathBuf>> {
    // Validate UUID format early.
    if Uuid::parse_str(id_str).is_err() {
        return Ok(None);
    }

    // Prefer DB lookup, then fall back to rollout file search.
    // TODO(jif): sqlite migration phase 1
    let archived_only = match subdir {
        SESSIONS_SUBDIR => Some(false),
        ARCHIVED_SESSIONS_SUBDIR => Some(true),
        _ => None,
    };
    let thread_id = ThreadId::from_string(id_str).ok();
    let mut unverified_db_path = None;
    let mut fallback_reason = state_db_ctx.is_none().then_some("db_unavailable");
    if let Some(state_db_ctx) = state_db_ctx
        && let Some(thread_id) = thread_id
    {
        match state_db_ctx
            .find_rollout_path_by_id(thread_id, archived_only)
            .await
        {
            Ok(Some(db_path)) => {
                if let Some(existing_db_path) =
                    compression::existing_rollout_path(db_path.as_path()).await
                {
                    match read_session_meta_line(&existing_db_path).await {
                        Ok(meta_line) if meta_line.meta.id == thread_id => {
                            return Ok(Some(existing_db_path));
                        }
                        Ok(meta_line) => {
                            tracing::error!(
                                "state db returned rollout path for thread {id_str} but file belongs to thread {}: {}",
                                meta_line.meta.id,
                                existing_db_path.display()
                            );
                            tracing::warn!(
                                "state db discrepancy during find_thread_path_by_id_str_in_subdir: mismatched_db_path"
                            );
                            codex_state::record_fallback(
                                "find_thread_path",
                                "mismatch",
                                /*telemetry_override*/ None,
                            );
                        }
                        Err(err) => {
                            tracing::debug!(
                                "state db returned rollout path for thread {id_str} that could not be verified: {}: {err}",
                                existing_db_path.display()
                            );
                            unverified_db_path = Some(existing_db_path);
                        }
                    }
                } else {
                    tracing::error!(
                        "state db returned stale rollout path for thread {id_str}: {}",
                        db_path.display()
                    );
                    tracing::warn!(
                        "state db discrepancy during find_thread_path_by_id_str_in_subdir: stale_db_path"
                    );
                    codex_state::record_fallback(
                        "find_thread_path",
                        "stale_path",
                        /*telemetry_override*/ None,
                    );
                }
            }
            Ok(None) => fallback_reason = Some("missing_row"),
            Err(err) => {
                tracing::warn!(
                    "state db find_rollout_path_by_id failed during find_path_query: {err}"
                );
                fallback_reason = Some("db_error");
            }
        }
    }

    let mut root = codex_home.to_path_buf();
    root.push(subdir);
    if !root.exists() {
        return Ok(unverified_db_path);
    }
    let (filename_match, filename_scan_error) = match find_thread_path_by_id_from_filenames(
        root.as_path(),
        id_str,
    )
    .await
    {
        Ok(path) => (path, None),
        Err(err) => {
            tracing::warn!(
                "rollout filename lookup failed during find_thread_path_by_id_str_in_subdir: {err}"
            );
            (None, Some(err))
        }
    };

    let found = match filename_match {
        Some(path) => Some(path),
        None => {
            // This is safe because we know the values are valid.
            #[allow(clippy::unwrap_used)]
            let limit = NonZero::new(1).unwrap();
            let options = file_search::FileSearchOptions {
                limit,
                respect_gitignore: false,
                ..Default::default()
            };

            let results = file_search::run(
                id_str,
                vec![root.clone()],
                options,
                /*cancel_flag*/ None,
            )
            .map_err(|e| io::Error::other(format!("file search failed: {e}")))?;

            let found = results
                .matches
                .into_iter()
                .map(|m| m.full_path())
                .find_map(compression::RolloutFile::from_path)
                .map(compression::RolloutFile::into_path);

            if found.is_none()
                && let Some(err) = filename_scan_error
            {
                return Err(err);
            }
            found
        }
    };
    if let Some(found_path) = found.as_ref() {
        tracing::debug!("state db missing rollout path for thread {id_str}");
        tracing::warn!(
            "state db discrepancy during find_thread_path_by_id_str_in_subdir: falling_back"
        );
        if let Some(reason) = fallback_reason {
            codex_state::record_fallback(
                "find_thread_path",
                reason,
                /*telemetry_override*/ None,
            );
        }
        state_db::read_repair_rollout_path(
            state_db_ctx,
            thread_id,
            archived_only,
            found_path.as_path(),
        )
        .await;
    }

    Ok(found.or(unverified_db_path))
}

async fn find_thread_path_by_id_from_filenames(
    root: &Path,
    id_str: &str,
) -> io::Result<Option<PathBuf>> {
    let Ok(target) = ThreadId::from_string(id_str) else {
        return Ok(None);
    };
    let mut newest = None;
    visit_rollout_filenames::<()>(
        root,
        /*excluded_path*/ None,
        |file_name| file_name.thread_id() == target,
        |file_name, path| {
            let rollout_id = Uuid::parse_str(&file_name.rollout_id().to_string()).ok();
            let Some(rollout_id) = rollout_id else {
                return ControlFlow::Continue(());
            };
            // Rollout filenames only encode timestamps to second precision, so use the UUIDv7
            // rollout ID as a deterministic tie-breaker when multiple files are created in the same
            // second.
            let candidate = (file_name.timestamp(), rollout_id, path);
            if newest.as_ref().is_none_or(|(timestamp, id, _)| {
                candidate.0 > *timestamp || (candidate.0 == *timestamp && candidate.1 > *id)
            }) {
                newest = Some(candidate);
            }
            ControlFlow::Continue(())
        },
    )
    .await?;
    Ok(newest.map(|(_timestamp, _id, path)| path))
}

async fn visit_rollout_filenames<T>(
    root: &Path,
    excluded_path: Option<&Path>,
    matches: impl Fn(&RolloutFileName) -> bool,
    mut visitor: impl FnMut(RolloutFileName, PathBuf) -> ControlFlow<T>,
) -> io::Result<Option<T>> {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let mut read_dir = match tokio::fs::read_dir(dir.as_path()).await {
            Ok(read_dir) => read_dir,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err),
        };
        while let Some(entry) = read_dir.next_entry().await? {
            let path = entry.path();
            let file_type = entry.file_type().await?;
            if file_type.is_dir() {
                stack.push(path);
                continue;
            }
            if !file_type.is_file() {
                continue;
            }
            // Check filename matches before RolloutFile::from_path(), which calls
            // Path::exists() to check for a compressed rollout's plain sibling.
            let Some(file_name) = path
                .file_name()
                .and_then(OsStr::to_str)
                .and_then(RolloutFileName::parse)
            else {
                continue;
            };
            if !matches(&file_name) {
                continue;
            }
            let Some(rollout_file) = compression::RolloutFile::from_path(path) else {
                continue;
            };
            let path = rollout_file.into_path();
            if let Some(excluded) = excluded_path
                && (path == excluded
                    || !tokio::fs::canonicalize(&path)
                        .await
                        .is_ok_and(|path| path != excluded))
            {
                continue;
            }
            if let ControlFlow::Break(found) = visitor(file_name, path) {
                return Ok(Some(found));
            }
        }
    }
    Ok(None)
}

async fn find_rollout_path_by_rollout_id_from_filenames(
    root: &Path,
    rollout_id: RolloutId,
    excluded_canonical_path: Option<&Path>,
) -> io::Result<Option<PathBuf>> {
    visit_rollout_filenames(
        root,
        excluded_canonical_path,
        |file_name| file_name.rollout_id() == rollout_id,
        |_file_name, path| ControlFlow::Break(path),
    )
    .await
}

/// Locate the newest rollout file owned by a thread ID.
///
/// A thread normally has one rollout file. `thread/revert` keeps the thread ID stable while
/// creating a new rollout file and switching the thread to it, so filesystem fallback matches the
/// stable thread ID encoded before any `_rollout-id` suffix and chooses the newest matching
/// filename.
///
/// SQLite can return its selected path directly. Returns `Ok(Some(path))` if found, `Ok(None)`
/// if not present or the ID is invalid.
pub async fn find_thread_path_by_id_str(
    codex_home: &Path,
    id_str: &str,
    state_db_ctx: Option<&codex_state::StateRuntime>,
) -> io::Result<Option<PathBuf>> {
    find_thread_path_by_id_str_in_subdir(codex_home, SESSIONS_SUBDIR, id_str, state_db_ctx).await
}

/// Locate the newest archived rollout file owned by a thread ID.
pub async fn find_archived_thread_path_by_id_str(
    codex_home: &Path,
    id_str: &str,
    state_db_ctx: Option<&codex_state::StateRuntime>,
) -> io::Result<Option<PathBuf>> {
    find_thread_path_by_id_str_in_subdir(codex_home, ARCHIVED_SESSIONS_SUBDIR, id_str, state_db_ctx)
        .await
}

/// Locate one immutable rollout file by its rollout ID across unarchived and archived storage.
///
/// Unlike [`find_thread_path_by_id_str`], this does not consult SQLite or choose among several
/// rollout files owned by one thread. It is for following `SessionMeta.history_base`.
pub async fn find_rollout_path_by_rollout_id(
    codex_home: &Path,
    rollout_id: RolloutId,
) -> io::Result<Option<PathBuf>> {
    find_rollout_path_by_rollout_id_excluding(
        codex_home, rollout_id, /*excluded_canonical_path*/ None,
    )
    .await
}

/// Find an immutable rollout, skipping the canonical path of a rejected copy when supplied.
pub async fn find_rollout_path_by_rollout_id_excluding(
    codex_home: &Path,
    rollout_id: RolloutId,
    excluded_canonical_path: Option<&Path>,
) -> io::Result<Option<PathBuf>> {
    for subdir in [SESSIONS_SUBDIR, ARCHIVED_SESSIONS_SUBDIR] {
        let path = find_rollout_path_by_rollout_id_from_filenames(
            codex_home.join(subdir).as_path(),
            rollout_id,
            excluded_canonical_path,
        )
        .await?;
        if path.is_some() {
            return Ok(path);
        }
    }
    Ok(None)
}

/// Locate a page's rollout IDs with one filename traversal per storage root.
///
/// Keeps the first match, searching active storage before archives. On a read error, stops
/// scanning and retains earlier matches, just as individual lookups would have found them.
pub async fn find_rollout_paths_by_rollout_ids(
    codex_home: &Path,
    rollout_ids: &[RolloutId],
) -> HashMap<RolloutId, PathBuf> {
    let ids: std::collections::HashSet<_> = rollout_ids.iter().copied().collect();
    let mut paths = HashMap::new();
    for subdir in [SESSIONS_SUBDIR, ARCHIVED_SESSIONS_SUBDIR] {
        if paths.len() == ids.len() {
            break;
        }
        if visit_rollout_filenames(
            &codex_home.join(subdir),
            /*excluded_path*/ None,
            |file_name| ids.contains(&file_name.rollout_id()),
            |file_name, path| {
                paths.entry(file_name.rollout_id()).or_insert(path);
                if paths.len() == ids.len() {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            },
        )
        .await
        .is_err()
        {
            break;
        }
    }
    paths
}

/// Prefetch a bounded set of active rollout paths for a history page.
///
/// The sibling directory supplies candidate IDs. They are resolved in the same traversal order as
/// [`find_rollout_path_by_rollout_id`] to preserve duplicate-ID selection; missing or stale paths
/// still require the normal lookup.
pub async fn prefetch_sibling_rollout_paths(
    codex_home: &Path,
    child_path: &Path,
    first_ancestor_id: RolloutId,
) -> io::Result<HashMap<RolloutId, PathBuf>> {
    let Some(child_name) = child_path
        .file_name()
        .and_then(OsStr::to_str)
        .and_then(RolloutFileName::parse)
    else {
        return Ok(HashMap::new());
    };
    // A thread's original rollout ends the chain of same-thread ancestors.
    if child_name.thread_id() == child_name.rollout_id()
        || first_ancestor_id == child_name.thread_id()
    {
        return Ok(HashMap::new());
    }
    let active_root = codex_home.join(SESSIONS_SUBDIR);
    let canonical_root = tokio::fs::canonicalize(&active_root).await?;
    let canonical_child = tokio::fs::canonicalize(child_path).await?;
    let Some(directory) = canonical_child
        .parent()
        .filter(|directory| directory.starts_with(&canonical_root))
    else {
        return Ok(HashMap::new());
    };
    let ids = files::collect_sibling_rollout_ids(
        directory,
        child_name.thread_id(),
        child_name.rollout_id(),
        first_ancestor_id,
    )
    .await?;
    if ids.len() < 2 || !ids.contains(&first_ancestor_id) {
        return Ok(HashMap::new());
    }

    let mut paths = HashMap::new();
    visit_rollout_filenames(
        &active_root,
        /*excluded_path*/ None,
        |file_name| ids.contains(&file_name.rollout_id()),
        |file_name, path| {
            paths.entry(file_name.rollout_id()).or_insert(path);
            if paths.len() == ids.len() {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        },
    )
    .await?;
    Ok(paths)
}

/// Extract the `YYYY/MM/DD` directory components from a rollout filename.
pub fn rollout_date_parts(file_name: &OsStr) -> Option<(String, String, String)> {
    let name = file_name.to_string_lossy();
    let date = name.strip_prefix("rollout-")?.get(..10)?;
    let year = date.get(..4)?.to_string();
    let month = date.get(5..7)?.to_string();
    let day = date.get(8..10)?.to_string();
    Some((year, month, day))
}
