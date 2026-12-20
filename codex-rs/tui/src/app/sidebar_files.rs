//! Inventory files and links for the owning conversation without moving its history cursor.

use super::thread_events::ThreadBufferedEvent;
use super::*;
use crate::app_server_session::ThreadParamsMode;
use crate::markdown_render::FileLink;
use crate::sidebar_chooser::FileRow;
use crate::terminal_hyperlinks::ReaderLink;
use crate::terminal_hyperlinks::preview_uri;
use crate::terminal_hyperlinks::reader_path;
use codex_app_server_protocol::PatchApplyStatus;
use codex_app_server_protocol::PatchChangeKind;
use codex_app_server_protocol::UserInput;
use codex_utils_path_uri::EnvironmentPathUri;
use codex_utils_path_uri::LegacyAppPathString;
use codex_utils_path_uri::PathUri;
use tokio_util::task::AbortOnDropHandle;

const LINK_SCAN_WIDTH: u16 = 100;

pub(super) struct Files {
    pub(super) entries: Vec<FileRow>,
    by_destination: HashMap<FileRow, usize>,
    // Cached paths and reader opens follow the portion confirmed by the current scan.
    confirmed: usize,
    pub(super) cwd: Option<PathUri>,
    inspect_local_paths: bool,
    pub(super) scan: Option<(uuid::Uuid, AbortOnDropHandle<()>)>,
    // Advance only after a successful page so reopening the chooser can retry a failed request.
    pub(super) next: Option<String>,
    needs_history_cursor: bool,
    seen_cursors: HashSet<String>,
    older_turn: Vec<codex_app_server_protocol::ThreadItemEntry>,
    review_mode: bool,
}

impl Files {
    fn new(cwd: Option<PathUri>, next: Option<String>, inspect_local_paths: bool) -> Self {
        Self {
            entries: Vec::new(),
            by_destination: HashMap::new(),
            confirmed: 0,
            cwd,
            inspect_local_paths,
            scan: None,
            next,
            needs_history_cursor: false,
            seen_cursors: HashSet::new(),
            older_turn: Vec::new(),
            review_mode: false,
        }
    }

    pub(super) fn connection_replaced(&mut self) {
        self.scan = None;
        self.needs_history_cursor = true;
        self.confirmed = 0;
        self.seen_cursors.clear();
        self.older_turn.clear();
        self.review_mode = false;
    }

    pub(super) fn apply_page(
        &mut self,
        page: codex_app_server_protocol::ThreadItemsListResponse,
    ) -> bool {
        let cursor = self.next.take();
        self.seen_cursors.extend(cursor);
        self.next = page
            .next_cursor
            .filter(|next| !self.seen_cursors.contains(next));
        let mut entries = Vec::new();
        for item in page.data {
            if self
                .older_turn
                .last()
                .is_some_and(|last| last.turn_id != item.turn_id)
            {
                self.finish_older_turn(&mut entries);
            }
            if matches!(
                item.item.payload,
                ThreadItemPayload::AgentMessage { .. }
                    | ThreadItemPayload::UserMessage { .. }
                    | ThreadItemPayload::Plan { .. }
                    | ThreadItemPayload::FileChange { .. }
                    | ThreadItemPayload::ImageGeneration(_)
                    | ThreadItemPayload::EnteredReviewMode { .. }
                    | ThreadItemPayload::ExitedReviewMode { .. }
            ) {
                self.older_turn.push(item);
            }
        }
        if self.next.is_none() {
            self.finish_older_turn(&mut entries);
        }
        self.extend_page(entries)
    }

    fn finish_older_turn(&mut self, entries: &mut Vec<FileRow>) {
        let handoff = self
            .older_turn
            .iter()
            .rposition(|entry| is_voice_handoff(&entry.item.payload));
        for (index, entry) in self.older_turn.drain(..).enumerate() {
            let item = &entry.item.payload;
            match item {
                ThreadItemPayload::ExitedReviewMode { .. } => self.review_mode = true,
                ThreadItemPayload::EnteredReviewMode { .. } => self.review_mode = false,
                ThreadItemPayload::UserMessage { .. } if self.review_mode => {}
                _ if handoff.is_some_and(|handoff| index < handoff)
                    && crate::chatwidget::is_private_realtime_agent_item(item) => {}
                _ => newest_item_entries(self.cwd.as_ref(), item, entries),
            }
        }
    }

    pub(super) fn extend(&mut self, entries: impl IntoIterator<Item = FileRow>) -> bool {
        let start = self.entries.len();
        for entry in entries {
            if self.by_destination.contains_key(&entry) {
                continue;
            }
            if self.inspect_local_paths
                && let FileRow::Link(path) = &entry
                && Path::new(path).is_absolute()
                && Path::new(path).is_dir()
            {
                continue;
            }
            self.by_destination
                .insert(entry.clone(), self.entries.len());
            self.entries.push(entry);
        }
        self.entries.len() != start
    }

    fn promote(&mut self, entries: impl IntoIterator<Item = FileRow>) -> bool {
        self.merge_history(/*start*/ 0, entries)
    }

    pub(super) fn extend_page(&mut self, entries: Vec<FileRow>) -> bool {
        if self.confirmed == self.entries.len() {
            let changed = self.extend(entries);
            self.confirmed = self.entries.len();
            return changed;
        }
        self.merge_history(self.confirmed, entries)
    }

    fn merge_history(&mut self, start: usize, entries: impl IntoIterator<Item = FileRow>) -> bool {
        let previous = self.entries.split_off(start);
        let (confirmed, cached) = previous.split_at(self.confirmed - start);
        self.by_destination.retain(|_, index| *index < start);
        self.extend(entries);
        self.restore(confirmed);
        self.confirmed = self.entries.len();
        self.restore(cached);
        self.entries[start..] != previous
    }

    // Restoring a known row doesn't need another filesystem check.
    fn restore(&mut self, rows: &[FileRow]) {
        for row in rows {
            if !self.by_destination.contains_key(row) {
                self.by_destination.insert(row.clone(), self.entries.len());
                self.entries.push(row.clone());
            }
        }
    }
}

fn promote_files(
    pane: &mut super::sidebar::SidebarPane,
    entries: impl IntoIterator<Item = FileRow>,
) -> bool {
    let selected = pane.chat_tabs().file(pane.choice).cloned();
    let Some(files) = pane.files.as_mut() else {
        return false;
    };
    if !files.promote(entries) {
        return false;
    }
    pane.restore_file_selection(selected.as_ref());
    pane.tabs_revision += 1;
    true
}

impl super::sidebar::SidebarPane {
    pub(super) fn restore_file_selection(&mut self, row: Option<&FileRow>) {
        if let Some(index) = row.and_then(|row| self.files.as_ref()?.by_destination.get(row)) {
            self.choice = self.chat_tabs().file_start() + index;
        }
    }
}

fn valid_path(path: &str) -> bool {
    !path.is_empty() && path.len() <= 4096 && !path.chars().any(char::is_control)
}

fn resolve(cwd: Option<&PathUri>, link: FileLink) -> Option<FileRow> {
    if !valid_path(&link.path) {
        return None;
    }
    let Some(cwd) = cwd else {
        return Some(FileRow::Link(link.path));
    };
    let path = LegacyAppPathString::from_string(link.path)
        .resolve_against(cwd, /*user_home_dir*/ None)
        .ok()?;
    if path.to_url().has_host() {
        return None;
    }
    let path = path.inferred_native_path_string();
    (path.len() <= 4096).then_some(FileRow::Link(path))
}

fn is_voice_handoff(item: &ThreadItemPayload) -> bool {
    matches!(item, ThreadItemPayload::UserMessage { content, .. }
        if crate::chatwidget::realtime_delegation_input(content).is_some())
}

/// A completed edit can come from a different executor or a nested patch cwd.
/// Only Markdown references are relative to the chat directory.
fn server_path(path: &Path, registered: Option<&PathUri>, cwd: Option<&PathUri>) -> Option<String> {
    let uri = match registered {
        Some(uri) => uri.clone(),
        None => LegacyAppPathString::from_string(path.to_str()?).to_inferred_path_uri()?,
    };
    server_reader_path(cwd, &preview_uri(uri)?)
}

fn server_reader_path(cwd: Option<&PathUri>, uri: &PathUri) -> Option<String> {
    if cwd.is_some_and(|dir| dir.infer_path_convention() != uri.infer_path_convention()) {
        return None;
    }
    reader_path(uri).filter(|name| valid_path(name))
}

fn item_entries(cwd: Option<&PathUri>, item: &ThreadItemPayload, entries: &mut Vec<FileRow>) {
    let mut markdown = |text: &str| {
        for file in crate::markdown_render::file_links(text, /*cwd*/ None) {
            entries.extend(resolve(cwd, file));
        }
    };
    match item {
        ThreadItemPayload::AgentMessage { text, .. } => markdown(text),
        ThreadItemPayload::Plan { text, .. } => markdown(text),
        ThreadItemPayload::UserMessage { content, .. }
            if crate::chatwidget::realtime_delegation_input(content).is_none() =>
        {
            for input in content {
                if let UserInput::Text { text, .. } = input {
                    markdown(text);
                }
            }
        }
        ThreadItemPayload::FileChange {
            changes,
            status: PatchApplyStatus::Completed,
            ..
        } => {
            for change in changes {
                let (path, uri) = match &change.kind {
                    PatchChangeKind::Delete => continue,
                    PatchChangeKind::Update {
                        move_path: Some(path),
                        move_path_uri,
                    } => (path.as_path(), move_path_uri.as_ref()),
                    PatchChangeKind::Add
                    | PatchChangeKind::Update {
                        move_path: None, ..
                    } => (Path::new(&change.path), change.path_uri.as_ref()),
                };
                // A bare rename destination inherits the source's executor.
                let owner = uri.or(change.path_uri.as_ref());
                let row = match owner.map(EnvironmentPathUri::environment_id) {
                    Some("local") => {
                        server_path(path, uri.map(EnvironmentPathUri::path), cwd).map(FileRow::Link)
                    }
                    Some(_) => continue,
                    None => path
                        .to_str()
                        .filter(|name| valid_path(name))
                        .map(|name| FileRow::Unowned(name.to_owned())),
                };
                entries.extend(row);
            }
        }
        ThreadItemPayload::ImageGeneration(image) if image.status == "completed" => {
            if let Some(uri) = crate::history_cell::saved_image_preview(image)
                && let Some(path) = server_reader_path(cwd, &uri)
            {
                entries.push(FileRow::Link(path));
            }
        }
        _ => {}
    }
}

fn newest_item_entries(
    cwd: Option<&PathUri>,
    item: &ThreadItemPayload,
    entries: &mut Vec<FileRow>,
) {
    let start = entries.len();
    item_entries(cwd, item, entries);
    entries[start..].reverse();
}

impl App {
    pub(super) async fn refresh_sidebar_files(
        &mut self,
        server: &AppServerSession,
        parent: ThreadId,
    ) {
        // Until replay finishes, the rendered cells can still belong to the previous thread.
        if server.thread_params_mode() == ThreadParamsMode::Cloud
            || self.pending_thread_switch_resets != 0
            || self.current_displayed_thread_id() != Some(parent)
        {
            return;
        }
        let Some(channel) = self.threads.thread_event_channels.get(&parent) else {
            return;
        };
        let mut entries = Vec::new();
        let (cwd, inspect_local_paths, file_preview_unavailable) = {
            let store = channel.store.lock().await;
            let Some(session) = &store.session else {
                return;
            };
            let cwd = session
                .default_environment_cwd
                .as_ref()
                .filter(|environment| environment.is_server_local)
                .and_then(|environment| environment.path.to_inferred_path_uri());
            let inspect_local_paths =
                server.thread_params_mode() == ThreadParamsMode::Embedded && cwd.is_some();
            for event in store.buffer.iter().rev() {
                if let ThreadBufferedEvent::Notification(event) = event
                    && let ServerNotification::ItemCompleted(item) = event.as_ref()
                    // User messages already contribute through their visible transcript cells.
                    && !matches!(item.item.payload, ThreadItemPayload::UserMessage { .. })
                    && (!store.is_realtime_delegated_turn(&item.turn_id)
                        || !crate::chatwidget::is_private_realtime_agent_item(&item.item.payload))
                {
                    newest_item_entries(cwd.as_ref(), &item.item.payload, &mut entries);
                }
            }
            let hidden = super::history_pagination::hidden_review_item_ids(&store.turns);
            for turn in store.turns.iter().rev() {
                let has_handoff = turn.item_payloads().any(is_voice_handoff);
                let mut turn_entries = Vec::new();
                let mut voice = store.is_realtime_delegated_turn(&turn.id) && !has_handoff;
                for item in turn.item_payloads() {
                    voice |= is_voice_handoff(item);
                    if !hidden.contains(&(turn.id.as_str(), item.id()))
                        && (!voice || !crate::chatwidget::is_private_realtime_agent_item(item))
                    {
                        item_entries(cwd.as_ref(), item, &mut turn_entries);
                    }
                }
                entries.extend(turn_entries.into_iter().rev());
            }
            let file_preview_unavailable =
                if session.windows_sandbox_host != WindowsSandboxHost::Local {
                    Some("Requires workspace on server host")
                } else if server.supports_local_windows_file_tabs() {
                    None
                } else if server.app_server_platform_family() == Some("windows")
                    || (cfg!(windows) && !server.uses_remote_workspace())
                    || cwd.as_ref().and_then(PathUri::infer_path_convention)
                        != Some(codex_utils_path_uri::PathConvention::Posix)
                {
                    Some("Preview unavailable on Windows")
                } else {
                    None
                };
            (cwd, inspect_local_paths, file_preview_unavailable)
        };
        let active = self
            .chat_widget
            .active_cell_transcript_hyperlink_lines(LINK_SCAN_WIDTH)
            .unwrap_or_default();
        let visible_links = self
            .thread_views
            .current()
            .transcript_cells
            .iter()
            // Skip tool output, which can require rendering and highlighting an entire patch.
            .filter(|cell| {
                let cell = cell.as_any();
                cell.is::<crate::history_cell::AgentMarkdownCell>()
                    || cell.is::<crate::history_cell::AgentMessageCell>()
                    || cell.is::<crate::history_cell::UserHistoryCell>()
                    || cell.is::<crate::history_cell::ProposedPlanCell>()
                    || cell.is::<crate::history_cell::ProposedPlanStreamCell>()
                    || cell.is::<crate::history_cell::DeliveredPromptCell>()
            })
            .flat_map(|cell| cell.transcript_hyperlink_lines(LINK_SCAN_WIDTH))
            .flat_map(|line| line.hyperlinks)
            .filter_map(|link| {
                let ReaderLink::Document(file) = link.sidebar_destination()? else {
                    return None;
                };
                resolve(cwd.as_ref(), file)
            });
        let active_links = active
            .into_iter()
            .flat_map(|line| line.hyperlinks)
            .filter_map(|link| {
                let ReaderLink::Document(file) = link.sidebar_destination()? else {
                    return None;
                };
                resolve(cwd.as_ref(), file)
            });
        let pane = self.threads.sidebars.entry(Some(parent)).or_default();
        pane.file_preview_unavailable = file_preview_unavailable;
        if pane.files.as_ref().is_some_and(|files| files.cwd != cwd) {
            pane.clear_files();
        }
        let files = pane.files.get_or_insert_with(|| {
            Files::new(
                cwd.clone(),
                server.older_item_cursor(parent).map(str::to_owned),
                inspect_local_paths,
            )
        });
        if std::mem::take(&mut files.needs_history_cursor) {
            // Resume may have missed files between the cached and newly hydrated windows.
            files.next = server.older_item_cursor(parent).map(str::to_owned);
        }
        let opened = pane
            .opened_files
            .iter()
            .map(|path| FileRow::Link(path.inferred_native_path_string()))
            .collect::<Vec<_>>();
        promote_files(
            pane,
            active_links.rev().chain(entries).chain(visible_links.rev()),
        );
        let Some(files) = pane.files.as_mut() else {
            return;
        };
        if files.extend(opened) {
            pane.tabs_revision += 1;
        }
        self.start_sidebar_files_scan(server, parent);
    }

    pub(super) fn start_sidebar_files_scan(&mut self, server: &AppServerSession, parent: ThreadId) {
        // Check the owner again after every page before issuing the next one.
        if self.current_displayed_thread_id() != Some(parent) || self.chooser_focus().is_none() {
            return;
        }
        let Some(files) = self
            .threads
            .sidebars
            .get_mut(&Some(parent))
            .and_then(|pane| pane.files.as_mut())
        else {
            return;
        };
        if files.scan.is_some() {
            return;
        }
        let Some(cursor) = files.next.clone() else {
            return;
        };
        let request = uuid::Uuid::new_v4();
        let tx = self.app_event_tx.clone();
        let mut view = server.request_view();
        let task = tokio::spawn(async move {
            let page = view
                .thread_items_page(
                    parent,
                    /*turn_id*/ None,
                    Some(cursor),
                    /*limit*/ 100,
                )
                .await
                .ok();
            tx.send(AppEvent::SidebarFilesLoaded {
                backend_id: view.backend_id(),
                parent,
                request,
                page,
            });
        });
        files.scan = Some((request, AbortOnDropHandle::new(task)));
    }

    pub(super) fn notice_sidebar_file_item(
        &mut self,
        thread: ThreadId,
        notification: &ServerNotification,
    ) {
        if let ServerNotification::ItemCompleted(item) = notification
            && matches!(
                item.item.payload,
                ThreadItemPayload::FileChange { .. } | ThreadItemPayload::ImageGeneration(_)
            )
            && let Some(pane) = self.threads.sidebars.get_mut(&Some(thread))
            && let Some(files) = pane.files.as_ref()
        {
            let mut entries = Vec::new();
            newest_item_entries(files.cwd.as_ref(), &item.item.payload, &mut entries);
            if !entries.is_empty() && promote_files(pane, entries) {
                self.chat_widget.request_redraw();
            }
        }
    }
}

#[cfg(test)]
#[path = "sidebar_files_tests.rs"]
mod tests;
