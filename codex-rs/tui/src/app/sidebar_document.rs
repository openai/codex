//! Files, folders and diffs share sidebar tabs. Folder visits stay within their tab,
//! separate from the link history used to restore the sidebar when a tab closes.

mod desktop_request;
mod diff;
pub(super) mod footer;
mod image_actions;
mod open_error;
mod path_actions;
mod watch;

#[cfg(test)]
#[path = "sidebar_document/cloud_tests.rs"]
mod cloud_tests;

pub(super) use self::path_actions::FileAction;
use self::path_actions::PathActions;
use super::sidebar::PaneFocus;
use super::sidebar::SidebarContent;
use super::*;
use crate::app_server_session::fs::ManualOpen;
use crate::app_server_session::fs::ResolvedDocument;
use crate::app_server_session::fs::same_document_path;
use crate::custom_terminal::Frame;
use crate::footer_hint::Hint;
use crate::footer_hint::HintFocus;
use crate::keymap::RuntimeKeymap;
use crate::markdown_render::FileLink;
use crate::markdown_render::PreviewTarget;
use crate::markdown_render::SourceLocation;
use crate::motion::MotionMode;
use crate::pets::ImageProtocol;
use crate::sidebar_chooser::ChooserScroll;
use crate::sidebar_chooser::Directory;
use crate::sidebar_image::DocumentContent;
use crate::sidebar_image::SidebarImage;
use crate::sidebar_tab_strip::SidebarTab;
use crate::terminal_hyperlinks::HyperlinkLine;
use crate::terminal_hyperlinks::visible_lines;
use crate::transcript_view::DocumentPosition;
use crate::transcript_view::DocumentTarget;
use crate::transcript_view::SourceTarget;
use crate::transcript_view::TranscriptView;
use crate::transcript_view::ViewAction;
use codex_app_server_client::AppServerPath;
use codex_utils_path_uri::PathUri;
use codex_utils_path_uri::RegisteredPath;
use color_eyre::eyre::eyre;
use ratatui::layout::Position;
use ratatui::widgets::Widget;
use tokio::sync::oneshot;
use unicode_segmentation::UnicodeSegmentation;

async fn load_model_document(
    read: impl Future<Output = Result<Vec<u8>>>,
    canceled: oneshot::Receiver<()>,
    path: &PathUri,
    location: Option<SourceLocation>,
) -> Result<DocumentContent> {
    let bytes = tokio::select! {
        biased;
        _ = canceled => return Err(eyre!("Preview closed")),
        result = read => result?,
    };
    // Dropping a blocking decoder's handle leaves it running. Keep the preview slot until it exits.
    decode_document(bytes, path, location).await
}

async fn decode_document(
    bytes: Vec<u8>,
    path: &PathUri,
    location: Option<SourceLocation>,
) -> Result<DocumentContent> {
    if !(FileLink {
        path: path.inferred_native_path_string(),
        location,
        environment: None,
    })
    .is_image()
    {
        return AppServerSession::preview_text(bytes).map(DocumentContent::Text);
    }
    tokio::task::spawn_blocking(move || match SidebarImage::decode(&bytes) {
        Ok(image) => Ok(DocumentContent::Image(Box::new(image))),
        Err(image_error) => AppServerSession::preview_text(bytes)
            .map(DocumentContent::Text)
            .map_err(|_| image_error),
    })
    .await?
}

#[derive(Debug)]
struct FileCell {
    source: String,
    language: Option<String>,
}

impl HistoryCell for FileCell {
    fn copy_source(&self) -> Option<&str> {
        Some(&self.source)
    }

    fn display_lines(&self, width: u16) -> Vec<Line<'static>> {
        visible_lines(self.display_hyperlink_lines(width))
    }

    fn transcript_hyperlink_lines(&self, width: u16) -> Vec<HyperlinkLine> {
        self.display_hyperlink_lines(width)
    }

    fn display_hyperlink_lines(&self, width: u16) -> Vec<HyperlinkLine> {
        if let Some(language) = &self.language {
            return crate::render::highlight::highlight_code_to_lines(&self.source, language)
                .into_iter()
                .map(HyperlinkLine::new)
                .collect();
        }
        crate::markdown_render::render_markdown_document(&self.source, width)
    }

    fn raw_lines(&self) -> Vec<Line<'static>> {
        crate::history_cell::raw_lines_from_source(&self.source)
    }
}

pub(super) struct DocumentRenderOptions<'a> {
    pub(super) motion: MotionMode,
    pub(super) frames: &'a tui::FrameRequester,
    pub(super) keymap: &'a RuntimeKeymap,
    pub(super) resize_preview: bool,
    pub(super) resize_hint: Option<&'a str>,
    pub(super) hint_focus: HintFocus,
    pub(super) image_protocol: Option<ImageProtocol>,
    pub(super) cell_size: Option<(u32, u32)>,
}

const MAX_MODEL_DOCUMENTS: usize = 8;

pub(super) enum DocumentOrigin {
    User { focus: bool },
    Model,
}

// Keep only the location and cursor. Returning always reads a fresh listing.
struct FolderVisit {
    path: PathUri,
    original_path: AppServerPath,
    choice: usize,
    scroll: ChooserScroll,
}

enum DocumentAccess {
    User,
    // Dropping the tab or replacing the backend cancels a pending snapshot.
    Model { load: Option<oneshot::Sender<()>> },
}

enum DocumentSource {
    File {
        thread: ThreadId,
        original_path: AppServerPath,
        cloud_root: Option<RegisteredPath>,
    },
    Diff(diff::DiffSource),
}

pub(super) struct Document {
    source: DocumentSource,
    parents: Vec<FolderVisit>,
    // Keep checking the listing identity until a child preview first succeeds.
    row_parent: Option<Arc<(u64, u64)>>,
    /// The preview path, or the working directory of the conversation that ran `/diff`.
    pub(super) path: PathUri,
    pub(super) watch: Option<watch::Subscription>,
    pub(super) backend: crate::backend_id::BackendId,
    link: Option<usize>,
    target: PreviewTarget,
    highlight_dismissed: bool,
    state: State,
    pub(super) path_actions: PathActions,
    access: DocumentAccess,
}

enum State {
    Loading(Instant, Option<DocumentPosition>),
    Failed {
        error: color_eyre::Report,
        position: Option<DocumentPosition>,
    },
    Image(Box<SidebarImage>),
    Directory(Box<Directory>),
    Ready {
        view: Box<TranscriptView>,
        cells: Vec<Arc<dyn HistoryCell>>,
        line_starts: Vec<usize>,
        target: Option<DocumentTarget>,
    },
}

fn remember_file(opened: &mut Vec<PathUri>, path: &PathUri) {
    if !opened
        .iter()
        .any(|previous| same_document_path(previous, path))
    {
        opened.push(path.clone());
    }
}

// A column or range selects literal syntax. A line alone navigates the rendered document.
fn render_markdown(title: &str, location: Option<SourceLocation>) -> bool {
    crate::markdown_render::is_markdown_file(title)
        && location.is_none_or(|loc| loc.start.column.is_none() && loc.end.is_none())
}

impl Document {
    fn navigate(&mut self, action: FileAction, opened: &mut Vec<PathUri>) -> Result<bool> {
        let DocumentSource::File { original_path, .. } = &mut self.source else {
            return Ok(false);
        };
        let target = match (action, &self.state) {
            (FileAction::OpenEntry(index), State::Directory(dir)) => {
                let Some((file, name)) = dir.visible_entry(index) else {
                    return Ok(false);
                };
                let child = self.path.to_abs_path()?.join_literal(name.as_ref());
                let path = PathUri::from_abs_path(&child);
                let original = original_path.join(name);
                let target = if *file {
                    remember_file(opened, &path);
                    PreviewTarget::File(None)
                } else {
                    PreviewTarget::Folder
                };
                self.parents.push(FolderVisit {
                    path: std::mem::replace(&mut self.path, path),
                    original_path: std::mem::replace(original_path, original),
                    choice: index,
                    scroll: dir.scroll,
                });
                self.row_parent = Some(Arc::new(dir.identity));
                self.state = State::Loading(Instant::now(), /*position*/ None);
                target
            }
            (FileAction::Back, _) => {
                let Some(folder) = self.parents.pop() else {
                    return Ok(false);
                };
                let listing =
                    Directory::returning(self.path.basename(), folder.choice, folder.scroll);
                self.state = State::Directory(Box::new(listing));
                self.path = folder.path;
                *original_path = folder.original_path;
                self.row_parent = None;
                PreviewTarget::Folder
            }
            _ => return Ok(false),
        };
        self.path_actions = PathActions::default();
        self.go_to(target);
        Ok(true)
    }

    fn new(
        source: DocumentSource,
        path: PathUri,
        backend: crate::backend_id::BackendId,
        target: PreviewTarget,
        state: State,
        access: DocumentAccess,
    ) -> Self {
        Self {
            source,
            parents: Vec::new(),
            row_parent: None,
            path,
            watch: None,
            backend,
            link: None,
            target,
            highlight_dismissed: false,
            state,
            access,
            path_actions: PathActions::default(),
        }
    }

    pub(super) fn is_diff(&self) -> bool {
        matches!(self.source, DocumentSource::Diff(_))
    }

    pub(super) fn is_cloud_file(&self) -> bool {
        matches!(&self.source, DocumentSource::File { cloud_root, .. } if cloud_root.is_some())
    }

    fn same_file(&self, path: &PathUri, root: Option<&RegisteredPath>) -> bool {
        let DocumentSource::File { cloud_root, .. } = &self.source else {
            return false;
        };
        match (cloud_root, root) {
            (None, None) => same_document_path(&self.path, path),
            // Windows directories can be case-sensitive even when the TUI runs on Linux.
            (Some(a), Some(b)) => {
                a.environment_id == b.environment_id
                    && a.path.to_url() == b.path.to_url()
                    && self.path.to_url() == path.to_url()
            }
            _ => false,
        }
    }

    fn can_go_back(&self) -> bool {
        !self.parents.is_empty()
            && self.path_actions.scroll.is_none()
            && self.path_actions_available()
    }

    pub(super) fn back_key_available(&self, keymap: &RuntimeKeymap) -> bool {
        self.can_go_back()
            && if self.directory().is_some() {
                keymap.list.action_for(KeyCode::Backspace.into()).is_none()
            } else {
                footer::key_available(keymap)(KeyCode::Backspace)
            }
    }

    pub(super) fn directory(&self) -> Option<&Directory> {
        match &self.state {
            State::Directory(directory) if self.path_actions.scroll.is_none() => Some(directory),
            _ => None,
        }
    }

    pub(super) fn link_view(&self) -> Option<&TranscriptView> {
        if self.path_actions.scroll.is_some() {
            return None;
        }
        match &self.state {
            State::Ready { view, .. } if !view.is_select_mode() => Some(view),
            _ => None,
        }
    }

    pub(super) fn owns_interaction_key(&self, key: KeyEvent) -> bool {
        matches!(&self.state, State::Ready { view, .. }
            if view.has_active_interaction() && view.owns_interaction_key(key))
    }

    pub(super) fn allows_tab_shortcut(&self, key: KeyEvent, keymap: &RuntimeKeymap) -> bool {
        if self.path_actions.desktop.is_pending() && key.code == KeyCode::Esc {
            return false;
        }
        if self.path_actions.scroll.is_some()
            && (key.code == KeyCode::Esc || keymap.list.cancel.is_pressed(key))
        {
            return false;
        }
        match &self.state {
            State::Ready { view, target, .. } => {
                !view.has_active_interaction()
                    && (key.code != KeyCode::Esc || (self.link.is_none() && target.is_none()))
            }
            _ => true,
        }
    }

    pub(super) fn path_actions_available(&self) -> bool {
        if self.is_diff() {
            return false;
        }
        match &self.state {
            State::Ready { view, .. } => self.link.is_none() && !view.has_active_interaction(),
            _ => true,
        }
    }

    pub(super) fn is_select_mode(&self) -> bool {
        matches!(&self.state, State::Ready { view, .. } if view.is_select_mode())
    }

    pub(super) fn is_search_editing(&self) -> bool {
        matches!(&self.state, State::Ready { view, .. } if view.is_search_editing())
    }

    pub(super) fn reader(&mut self) -> Option<(&mut TranscriptView, &[Arc<dyn HistoryCell>])> {
        match &mut self.state {
            State::Ready { view, cells, .. } => Some((view, cells)),
            _ => None,
        }
    }

    fn title(&self) -> String {
        self.path.basename().unwrap_or_default()
    }

    fn opens_live_on_enter(&self) -> bool {
        if !matches!(self.access, DocumentAccess::Model { .. }) {
            return false;
        }
        match &self.state {
            State::Ready { .. } | State::Image(_) => {
                self.link.is_none() && !self.owns_interaction_key(KeyCode::Enter.into())
            }
            State::Failed { error, .. } => error.is::<ManualOpen>(),
            State::Loading(..) | State::Directory(_) => false,
        }
    }

    fn is_model_snapshot(&self) -> bool {
        matches!(self.access, DocumentAccess::Model { .. })
            && matches!(self.state, State::Ready { .. } | State::Image(_))
    }

    pub(super) fn model_loading(&self) -> bool {
        matches!(self.access, DocumentAccess::Model { load: Some(_) })
    }

    pub(super) fn connection_replaced(&mut self) {
        self.watch = None;
        self.path_actions.set_local_file(/*file*/ None);
        if let DocumentAccess::Model { load } = &mut self.access {
            *load = None;
        }
        if self.is_cloud_file() || matches!(self.state, State::Loading(..)) {
            self.state = State::Failed {
                error: eyre!("Connection changed. Reopen this file to try again."),
                position: None,
            };
        }
    }

    fn position(&self) -> Option<DocumentPosition> {
        match &self.state {
            State::Ready { view, .. } => view.document_position(),
            State::Loading(_, position) | State::Failed { position, .. } => *position,
            State::Image(_) | State::Directory(_) => None,
        }
    }

    fn ready(
        &self,
        cells: Vec<Arc<dyn HistoryCell>>,
        line_starts: Vec<usize>,
        target: Option<DocumentTarget>,
    ) -> State {
        let mut view = Box::<TranscriptView>::default();
        view.document_links = !self.is_diff();
        view.show_follow_control = false;
        if let Some(position) = self.position() {
            view.restore_document_position(&cells, position);
        } else {
            view.jump_to_offset(&cells, /*offset*/ 0);
            if self.target.location().is_some() {
                view.queue_document_jump(target);
            }
        }
        State::Ready {
            view,
            cells,
            line_starts,
            target: target.filter(|_| !self.highlight_dismissed),
        }
    }

    pub(super) fn loaded(&mut self, result: Result<DocumentContent>) {
        if let DocumentAccess::Model { load } = &mut self.access {
            *load = None;
        }
        let position = self.position();
        self.state = match result {
            Ok(DocumentContent::Directory(identity, entries)) => {
                self.target = PreviewTarget::Folder;
                let mut directory = match &mut self.state {
                    State::Directory(previous) => std::mem::take(previous),
                    _ => Box::<Directory>::default(),
                };
                directory.identity = identity;
                directory.replace(entries);
                State::Directory(directory)
            }
            Ok(DocumentContent::Image(image)) => State::Image(image),
            Ok(DocumentContent::Text(source)) => {
                if let State::Ready { cells, .. } = &self.state
                    && cells[0].copy_source() == Some(source.as_str())
                {
                    return;
                }
                self.link = None;
                let title = self.title();
                let code = !render_markdown(&title, self.target.location());
                const MAX_SOURCE_BYTES: usize = 1024 * 1024;
                let cloud_markdown = !code && self.is_cloud_file();
                if (code || cloud_markdown) && source.len() > MAX_SOURCE_BYTES {
                    self.state = State::Failed {
                        error: eyre!("Source preview limit is 1 MiB"),
                        position,
                    };
                    return;
                }
                // Like the transcript layout, count one LF per logical line, including CRLF input.
                let mut start = 0;
                let line_starts = if code {
                    source
                        .lines()
                        .map(|line| {
                            let offset = start;
                            start += line.len() + 1;
                            offset
                        })
                        .collect::<Vec<_>>()
                } else {
                    Vec::new()
                };
                const MAX_SOURCE_LINES: usize = 10_000;
                if line_starts.len() > MAX_SOURCE_LINES
                    || (cloud_markdown && source.lines().nth(MAX_SOURCE_LINES).is_some())
                {
                    self.state = State::Failed {
                        error: eyre!("Source preview limit is {MAX_SOURCE_LINES} lines"),
                        position,
                    };
                    return;
                }
                let language = code.then(|| {
                    title
                        .rsplit_once('.')
                        .map_or(title.as_str(), |(_, ext)| ext)
                        .to_owned()
                });
                let target = self
                    .target
                    .location()
                    .and_then(|loc| document_target(&source, &line_starts, loc));
                self.ready(
                    vec![Arc::new(FileCell { source, language })],
                    line_starts,
                    target,
                )
            }
            Err(error) => State::Failed { error, position },
        };
        if !matches!(self.state, State::Failed { .. }) {
            self.row_parent = None;
        }
    }

    fn go_to(&mut self, target: PreviewTarget) {
        let location = target.location();
        let title = self.title();
        let markdown = render_markdown(&title, location);
        let change_mode = markdown != render_markdown(&title, self.target.location());
        self.target = target;
        self.highlight_dismissed = false;
        self.link = None;
        self.path_actions.dismiss();
        // A new line target or a switch back to rendered Markdown needs fresh offsets.
        if (location.is_some() || change_mode)
            && let State::Loading(_, position) = &mut self.state
        {
            *position = None;
        }
        let State::Ready {
            view,
            cells,
            line_starts,
            target,
        } = &mut self.state
        else {
            return;
        };
        let Some(source) = cells[0].copy_source() else {
            return;
        };
        if change_mode {
            let source = source.to_owned();
            self.state = State::Loading(Instant::now(), /*position*/ None);
            self.loaded(Ok(DocumentContent::Text(source)));
        } else {
            *target = location.and_then(|location| document_target(source, line_starts, location));
            if location.is_some() {
                view.end_select_mode();
                view.end_selection(cells);
                view.cancel_search();
                view.queue_document_jump(*target);
            } else {
                view.cancel_beginning();
            }
        }
    }

    pub(super) fn paint(
        &mut self,
        panel: Rect,
        frame: &mut Frame<'_>,
        options: DocumentRenderOptions<'_>,
    ) -> Option<Position> {
        let DocumentRenderOptions {
            motion,
            frames,
            keymap,
            resize_hint,
            hint_focus,
            resize_preview,
            image_protocol,
            cell_size,
        } = options;
        self.path_actions.begin_frame(frames);
        let buf = &mut *frame.buffer;
        let [_, area] = side_pane::tab_and_body(panel);
        ratatui::widgets::Clear.render(area, buf);
        let mut body = area.inner(ratatui::layout::Margin::new(1, 0));
        if let Some(top) = self.path_actions.scroll {
            let [path_body, footer] = crate::sidebar_chooser::file_path_areas(panel);
            let line = if let Some(hint) = resize_hint {
                crate::sidebar_chooser::resize_hint(hint, footer.width)
            } else {
                self.path_actions
                    .footer_lines(
                        Vec::new(),
                        footer,
                        /*max_rows*/ 1,
                        keymap,
                        |_| true,
                        hint_focus,
                    )
                    .pop()
                    .unwrap_or_default()
            };
            line.render(footer, buf);
            crate::sidebar_chooser::paint_file_path(
                path_body,
                &self.path.inferred_native_path_string(),
                top,
                buf,
            );
            return None;
        }
        if self.is_model_snapshot() && body.height > 1 {
            let open = (hint_focus.is_active() && self.opens_live_on_enter())
                .then(|| Hint::key("enter", "open live"));
            let banner = std::iter::once(Hint::Status("Snapshot".dim().into())).chain(open);
            HintFocus::Active
                .render_row(banner, body.width)
                .line
                .render(Rect { height: 1, ..body }, buf);
            body.y += 1;
            body.height -= 1;
        }
        let path_actions_available = self.path_actions_available() && body.height > 2;
        let footer_limit = self.path_actions.footer_limit();
        let mut back = self.can_go_back().then(|| Hint::Button {
            key: self.back_key_available(keymap).then(|| "⌫".to_owned()),
            label: "back",
            action: FileAction::Back,
            before_focus: true,
        });
        if !matches!(self.state, State::Ready { .. }) {
            let close = || {
                Hint::Key(
                    crate::key_hint::plain(KeyCode::Esc).display_label(),
                    "close".into(),
                )
            };
            let (mut base, max_rows) = match &mut self.state {
                State::Directory(directory) => {
                    // Hiding Open for an offscreen selection must not move that row back into view.
                    let reserved = body.height.saturating_sub(2).min(footer_limit);
                    (directory.hints(keymap, body.height - reserved), reserved)
                }
                State::Image(_) => (
                    vec![close(), Hint::Key("←/→".into(), "tabs".into())],
                    body.height.saturating_sub(1).min(footer_limit),
                ),
                State::Failed { error, .. } => {
                    let count = open_error::lines(&self.path, error, body.width).len();
                    let close = (count + 2 < usize::from(body.height)).then(close);
                    (
                        close.into_iter().collect(),
                        body.height
                            .saturating_sub(count.min(usize::from(u16::MAX)) as u16)
                            .min(footer_limit),
                    )
                }
                State::Loading(..) => (Vec::new(), body.height.saturating_sub(1).min(2)),
                State::Ready { .. } => unreachable!(),
            };
            if let Some(hint) = resize_hint {
                let line = crate::sidebar_chooser::resize_hint(hint, body.width);
                footer::paint(&mut body, vec![line], buf);
            } else if max_rows > 0 {
                let lines = if path_actions_available {
                    if let Some(back) = back.take() {
                        base.insert(0, back);
                    }
                    let folder = self.directory().is_some();
                    self.path_actions.footer_lines(
                        base,
                        body,
                        usize::from(max_rows),
                        keymap,
                        |code| {
                            let key = code.into();
                            path_actions::available(keymap)(code)
                                && (!folder
                                    || (keymap.list.action_for(key).is_none()
                                        && !keymap.list.reveal_in_file_manager.is_pressed(key)))
                        },
                        hint_focus,
                    )
                } else {
                    hint_focus.render_lines(base, body.width, usize::from(max_rows.min(1)))
                };
                footer::paint(&mut body, lines, buf);
                if self.directory().is_some() {
                    body.height = area.height.saturating_sub(max_rows);
                }
            }
        }
        match &mut self.state {
            State::Directory(dir) => dir.paint(
                body,
                buf,
                &self.path,
                hint_focus.is_active(),
                |index, rect| {
                    self.path_actions
                        .targets
                        .push((FileAction::OpenEntry(index), rect));
                },
            ),
            State::Image(image) => {
                let actions = (path_actions_available && resize_hint.is_none() && !resize_preview)
                    .then_some(&mut self.path_actions);
                frame.image_placements.extend(image.paint(
                    body,
                    buf,
                    image_protocol,
                    cell_size,
                    |area, buf| image_actions::paint(area, buf, actions),
                ));
            }
            State::Loading(started, _) => {
                let glyph = crate::motion::loading_glyph(*started, motion, frames);
                Line::from(vec![
                    ratatui::text::Span::styled(glyph, crate::style::accent_style()),
                    " ".into(),
                    "Opening…".dim(),
                ])
                .render(body, buf);
            }
            State::Failed { error, .. } => {
                let mut lines = open_error::lines(&self.path, error, body.width);
                // On short panes, keep the space for the filename and recovery message.
                if lines.len() + 1 < usize::from(body.height) {
                    lines.insert(0, Line::default());
                }
                Paragraph::new(lines).render(body, buf);
            }
            State::Ready {
                view,
                cells,
                line_starts,
                target,
            } => {
                let refreshing = matches!(&self.source, DocumentSource::Diff(source) if source.pending.is_some());
                view.set_document_resize_preview(resize_preview);
                view.set_keymap_bindings(keymap);
                if view.tick_selection(cells) {
                    frames.schedule_frame_in(std::time::Duration::from_millis(45));
                }
                if view.advance_search(cells) {
                    frames.schedule_frame();
                }
                let footer = hint_focus
                    .is_active()
                    .then(|| view.footer_with_navigation(body.width, motion, "Esc close"))
                    .flatten();
                let text: ratatui::text::Text<'_> = if let Some(hint) = resize_hint {
                    crate::sidebar_chooser::resize_hint(hint, body.width).into()
                } else if let Some(footer) = &footer
                    && view.has_active_interaction()
                {
                    footer.text.clone()
                } else {
                    let escape = if self.link.is_some() {
                        "clear link"
                    } else if target.is_some() {
                        "clear highlight"
                    } else {
                        "close"
                    };
                    let esc = crate::key_hint::plain(KeyCode::Esc).display_label();
                    let mut hints: Vec<_> = back.into_iter().collect();
                    hints.push(Hint::Key(esc, escape.into()));
                    let available = footer::key_available(keymap);
                    if self.link.is_some() && available(KeyCode::Enter) {
                        hints.push(Hint::Key("enter".into(), "open link".into()));
                    }
                    let link = (view.document_links && available(KeyCode::Tab))
                        .then(|| Hint::Key("Tab".into(), "link".into()));
                    hints.extend(footer::reading_hints(
                        keymap,
                        footer::PagerHints::WithChords,
                        link,
                    ));
                    let max_rows = usize::from(body.height.saturating_sub(1).min(footer_limit));
                    if path_actions_available {
                        self.path_actions
                            .footer_lines(
                                hints,
                                body,
                                max_rows,
                                keymap,
                                |code| available(code) && path_actions::available(keymap)(code),
                                hint_focus,
                            )
                            .into()
                    } else {
                        let query = (!hint_focus.is_active())
                            .then(|| view.search_footer(body.width).map(|(query, _)| query))
                            .flatten();
                        let rows = max_rows.saturating_sub(usize::from(query.is_some())).min(1);
                        query
                            .into_iter()
                            .chain(hint_focus.render_lines(hints, body.width, rows))
                            .collect::<Vec<_>>()
                            .into()
                    }
                };
                let now = Instant::now();
                let height = (text.height() as u16).min(body.height.saturating_sub(1));
                let gap_height = u16::from(height > 0 && body.height - height > 1);
                let content = Rect {
                    height: body.height - height - gap_height,
                    ..body
                };
                let mut viewport = content;
                if content.width > 2 {
                    viewport.width -= 1;
                }
                view.render_document(
                    viewport,
                    buf,
                    cells,
                    line_starts,
                    target.filter(|_| self.link.is_none() && !view.has_active_interaction()),
                );
                if let Some(index) = self.link {
                    view.paint_document_link(cells, index, buf);
                }
                let gap =
                    (gap_height > 0).then(|| Rect::new(body.x, content.bottom(), body.width, 1));
                view.paint_document_scroll_indicators(content, buf, cells);
                if let Some(delay) = view.render_composer_gap(
                    gap.filter(|_| !refreshing),
                    /*hint*/ None,
                    buf,
                    now,
                ) {
                    frames.schedule_frame_in(delay);
                }
                if refreshing && let Some(gap) = gap {
                    Line::from("Refreshing…".dim()).render(gap, buf);
                }
                if height > 0 {
                    let footer_area =
                        Rect::new(body.x, content.bottom() + gap_height, body.width, height);
                    Paragraph::new(text).render(footer_area, buf);
                    if resize_hint.is_none()
                        && let Some(column) = footer.and_then(|footer| footer.cursor_column)
                    {
                        return Some(Position::new(body.x + column, footer_area.y));
                    }
                }
            }
        }
        None
    }
}

fn document_target(
    source: &str,
    starts: &[usize],
    location: SourceLocation,
) -> Option<DocumentTarget> {
    if starts.is_empty() && !source.is_empty() {
        let line_end = source
            .split_inclusive('\n')
            .take(location.start.line)
            .map(str::len)
            .sum();
        return Some(DocumentTarget::Markdown { line_end });
    }
    source_target(source, starts, location).map(DocumentTarget::Source)
}

fn source_target(source: &str, starts: &[usize], location: SourceLocation) -> Option<SourceTarget> {
    let index = (location.start.line - 1).min(starts.len().saturating_sub(1));
    let offset = source_offset(source, starts, index, location.start.column.unwrap_or(1))?;
    let mark_column = location.end.is_none() || location.start.column.is_some();
    let (last_line, last_offset) = if let Some(end) = location.end {
        let line = end.line.min(starts.len());
        let last = match end.column {
            Some(column) if end.line == line => source_offset(source, starts, line - 1, column)?,
            // A missing column or a range past EOF includes the entire last line.
            Some(_) | None => starts.get(line).map_or(usize::MAX, |next| next - 1),
        };
        (line, last)
    } else {
        (index + 1, offset)
    };
    Some(SourceTarget {
        first_line: index + 1,
        last_line,
        offset,
        last_offset,
        mark_column,
    })
}

// Both endpoints use the reader's normalized newlines and grapheme boundaries.
fn source_offset(source: &str, starts: &[usize], index: usize, column: usize) -> Option<usize> {
    let start = *starts.get(index)?;
    let line = source.lines().nth(index)?;
    let column = line
        .char_indices()
        .nth(column - 1)
        .map_or(line.len(), |(byte, _)| byte);
    let column = if column == line.len() {
        column
    } else {
        line.grapheme_indices(/*is_extended*/ true)
            .take_while(|(byte, _)| *byte <= column)
            .last()
            .map_or(0, |(byte, _)| byte)
    };
    Some(start + column)
}

impl App {
    pub(super) fn cancel_hidden_sidebar_primary(&mut self, tui: &tui::Tui) {
        let parent = self.sidebar_parent();
        let visible = tui.is_owned_screen()
            && tui.is_terminal_focused()
            && self.overlay.is_none()
            && self.conversation_frame.panel_area().is_some();
        for (owner, pane) in &mut self.threads.sidebars {
            pane.cancel_hidden_document_primary(visible && *owner == parent);
        }
    }

    pub(super) fn focused_document(&self) -> Option<&Document> {
        if self.panel_focus() != Some(PaneFocus::Sidebar) {
            return None;
        }
        let pane = self.sidebar()?;
        let SidebarContent::Document(id) = pane.visible_content()? else {
            return None;
        };
        pane.documents.get(&id)
    }

    pub(super) fn document_preview_available(
        &self,
        tui: &tui::Tui,
        server: &AppServerSession,
    ) -> bool {
        self.conversation_focus_available(tui)
            && self.sidebar_chooser_available()
            && (server.thread_params_mode() == crate::ThreadParamsMode::Cloud
                || server.supports_document_previews()
                || server.supports_local_windows_file_tabs())
            && self.current_displayed_thread_id().is_some()
    }

    pub(super) fn refresh_transcript_document_links(&self) {
        crate::markdown_render::preferences::set_document_links(
            crate::markdown_render::preferences::DocumentLinks::for_session(
                self.app_server_target.thread_params_mode(),
                self.local_settings.workspace_enabled(&self.config),
            ),
        );
    }

    fn can_open_on_desktop(&self, server: &AppServerSession, source: ThreadId) -> bool {
        !self.reconnect.offline
            && self.pending_thread_switch_resets == 0
            && !self.app_server_target.uses_remote_workspace()
            && self.thread_backend_id(source) == Some(server.backend_id())
            && crate::projectless::has_only_local_environments(&self.environment_manager)
            && server.can_use_local_desktop()
    }

    /// Only a click in a transcript can hand a file to the desktop. The Files
    /// chooser and links inside a reader always navigate within the sidebar.
    pub(super) fn open_transcript_link(
        &mut self,
        tui: &tui::Tui,
        server: &AppServerSession,
        source: ThreadId,
        link: FileLink,
    ) {
        let Some(focused_thread) = self.current_displayed_thread_id() else {
            return;
        };
        // A delayed fallback must not steal focus from the next file click.
        self.sidebar_mut().desktop_click = None;
        // Sixel can learn cell dimensions on a later resize. The sidebar owns
        // that repaint, so route by protocol even before the first measurement.
        let images = !cfg!(windows) && self.transcript_view.image_protocol.is_some();
        let original = AppServerPath::from_app_server(link.path.clone());
        if let Some(action) = crate::sidebar_file::transcript_action(&link, images)
            && let Some(cwd) = self.terminal_file_link_workspace(source)
            && self.document_request_is_current(tui, server, focused_thread, source)
            && self.can_open_on_desktop(server, source)
            && let Ok(path) = crate::app_server_session::fs::resolve_preview_path(&original, &cwd)
        {
            let request = desktop_request::DesktopRequest::start(
                tui, server, source, original, path, /*desktop_preview*/ None, action,
            );
            let tx = self.app_event_tx.clone();
            let backend_id = server.backend_id();
            let task = tokio::spawn(async move {
                if !request.succeeded().await {
                    tx.send(AppEvent::OpenSidebarDocument {
                        fallback_for: Some(tokio::task::id()),
                        backend_id,
                        focused_thread,
                        source,
                        link,
                    });
                }
            });
            let pane = self.sidebar_mut();
            pane.focus_document_request = None;
            pane.desktop_click = Some(tokio_util::task::AbortOnDropHandle::new(task));
        } else {
            self.queue_document_open(server, source, link);
        }
    }

    pub(super) fn queue_document_open(
        &self,
        server: &AppServerSession,
        source: ThreadId,
        link: FileLink,
    ) {
        if let Some(focused_thread) = self.current_displayed_thread_id() {
            self.app_event_tx.send(AppEvent::OpenSidebarDocument {
                fallback_for: None,
                backend_id: server.backend_id(),
                focused_thread,
                source,
                link,
            });
        }
    }

    /// Keep a delayed file request tied to the chat with focus and the chat containing the link.
    pub(super) fn document_request_is_current(
        &self,
        tui: &tui::Tui,
        server: &AppServerSession,
        focused_thread: ThreadId,
        source: ThreadId,
    ) -> bool {
        self.document_preview_available(tui, server)
            && self
                .view_for_thread(source)
                .is_some_and(|view| view.chat_widget.has_preview_workspace())
            && self.current_displayed_thread_id() == Some(focused_thread)
            && (focused_thread == source
                || super::side_pane::layout(self, tui, tui.terminal.last_known_screen_size.into())
                    .is_some_and(|panes| panes.passive_thread == source))
    }

    pub(super) fn open_document(
        &mut self,
        tui: &tui::Tui,
        server: &AppServerSession,
        source: ThreadId,
        link: FileLink,
    ) {
        let target = link.target();
        let path = AppServerPath::from_app_server(link.path);
        let Some(focused_thread) = self.current_displayed_thread_id() else {
            return;
        };
        let Some(parent) = self.sidebar_parent() else {
            return;
        };
        let resolver = server.file_system();
        let backend_id = server.backend_id();
        let request = uuid::Uuid::new_v4();
        let pane = self.sidebar_mut();
        pane.agents.pending_link = None;
        pane.desktop_click = None;
        pane.focus_document_request = Some(request);
        self.app_event_tx.send_when_ready(async move {
            let environment = link.environment.as_ref().and_then(|slot| slot.get());
            let resolved = resolver
                .resolve_document(source, &path, environment)
                .await
                .map_err(|error| format!("{error:#}"));
            AppEvent::SidebarDocumentResolved {
                backend_id,
                focused_thread,
                parent,
                source,
                request,
                original_path: path,
                path: resolved,
                target,
            }
        });
        tui.frame_requester().schedule_frame();
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "The safe read needs both paths, and the caller supplies navigation and focus."
    )]
    pub(super) async fn open_resolved_document(
        &mut self,
        tui: &mut tui::Tui,
        server: &mut AppServerSession,
        source: ThreadId,
        original_path: AppServerPath,
        path: ResolvedDocument,
        target: PreviewTarget,
        focus: bool,
    ) -> Result<()> {
        if let Some(id) = self.open_document_tab(
            server,
            source,
            original_path,
            path,
            target,
            DocumentOrigin::User { focus },
        ) {
            if !focus {
                tui.frame_requester().schedule_frame();
            } else if self.chooser_focus() == Some(PaneFocus::Sidebar) {
                self.activate_sidebar_tab(tui, server, SidebarTab::Document(id))
                    .await?;
            } else {
                self.follow_sidebar_link(tui, server, sidebar_visibility::Link::Document(id))
                    .await?;
            }
        }
        Ok(())
    }

    fn document_event_sender(&mut self, server: &AppServerSession) -> AppEventSender {
        // Reconnecting a local daemon replaces the UI queue while Cloud reads are in flight.
        if server.thread_params_mode() == crate::ThreadParamsMode::Cloud {
            self.backend_completion_sender(server.backend_id())
        } else {
            self.app_event_tx.clone()
        }
    }

    pub(super) fn open_document_tab(
        &mut self,
        server: &AppServerSession,
        source: ThreadId,
        original_path: AppServerPath,
        resolved: ResolvedDocument,
        target: PreviewTarget,
        origin: DocumentOrigin,
    ) -> Option<uuid::Uuid> {
        let ResolvedDocument { path, cloud_root } = resolved;
        let parent = self.sidebar_parent()?;
        let backend_id = server.backend_id();
        let tx = self.document_event_sender(server);
        // Direct links never take over a tab browsing another folder.
        let existing = self.sidebar().and_then(|pane| {
            pane.visible_content()
                .and_then(SidebarContent::tab)
                .into_iter()
                .chain(pane.chat_tabs().ids.iter().copied())
                .find_map(|tab| {
                    let SidebarTab::Document(id) = tab else {
                        return None;
                    };
                    let doc = pane.documents.get(&id)?;
                    let compatible = match target {
                        PreviewTarget::Folder => doc.target == PreviewTarget::Folder,
                        PreviewTarget::File(_) => doc.target != PreviewTarget::Folder,
                        PreviewTarget::Unknown => {
                            doc.target != PreviewTarget::Folder
                                || matches!(doc.state, State::Directory(_))
                        }
                    };
                    (compatible
                        && doc.parents.is_empty()
                        && doc.backend == backend_id
                        && doc.same_file(&path, cloud_root.as_ref()))
                    .then_some(id)
                })
        });
        if let Some(id) = existing {
            let doc = self.sidebar_mut().documents.get_mut(&id)?;
            match (&origin, &doc.access) {
                (DocumentOrigin::User { focus: false }, _) => return None,
                (DocumentOrigin::User { focus: true }, DocumentAccess::User)
                    if !matches!(doc.state, State::Failed { .. }) =>
                {
                    if doc.target == PreviewTarget::Folder {
                        doc.go_to(PreviewTarget::Folder);
                        doc.source = DocumentSource::File {
                            thread: source,
                            original_path,
                            cloud_root,
                        };
                    } else if cloud_root.is_some() {
                        // Retain only the reading position while the login is rechecked.
                        doc.state = State::Loading(Instant::now(), doc.position());
                        doc.go_to(target);
                        doc.subscribe(id, parent, server, tx);
                    } else {
                        doc.go_to(target);
                    }
                    return Some(id);
                }
                (DocumentOrigin::Model, DocumentAccess::User) if matches!(doc.source, DocumentSource::File { thread, .. } if thread == source) =>
                {
                    if matches!(doc.state, State::Directory(_)) {
                        return None;
                    }
                    // Keep the existing live tab and its watch.
                    if target.location().is_some() {
                        doc.go_to(target);
                    }
                    return Some(id);
                }
                (DocumentOrigin::Model, DocumentAccess::User) => return None,
                _ => self.sidebar_mut().remove_document(id),
            }
        }
        if matches!(origin, DocumentOrigin::Model)
            && self
                .threads
                .sidebars
                .values()
                .flat_map(|pane| pane.documents.values())
                .filter(|doc| matches!(doc.access, DocumentAccess::Model { .. }))
                .count()
                >= MAX_MODEL_DOCUMENTS
        {
            self.chat_widget.add_warning_message(
                "Close a model-opened sidebar tab to open another model preview.".to_owned(),
            );
            return None;
        }
        let request = uuid::Uuid::new_v4();
        let access = match origin {
            DocumentOrigin::User { .. } => DocumentAccess::User,
            DocumentOrigin::Model => {
                let reader = server.request_view();
                let task_tx = tx.clone();
                let task_path = path.clone();
                let task_original = original_path.clone();
                let (cancel, canceled) = oneshot::channel();
                tokio::spawn(async move {
                    let mut local_file = None;
                    let read = reader.read_model_snapshot(
                        source,
                        &task_original,
                        &task_path,
                        &mut local_file,
                    );
                    let result =
                        load_model_document(read, canceled, &task_path, target.location()).await;
                    let local_file = reader
                        .file_system()
                        .verified_file(source, &task_original, &task_path, local_file)
                        .await;
                    task_tx.send(AppEvent::SidebarDocumentLoaded {
                        backend_id,
                        parent,
                        tab: request,
                        request,
                        local_file,
                        result,
                    });
                });
                DocumentAccess::Model { load: Some(cancel) }
            }
        };
        let pane = self.sidebar_mut();
        if matches!(access, DocumentAccess::User)
            && cloud_root.is_none()
            && target != PreviewTarget::Folder
        {
            remember_file(&mut pane.opened_files, &path);
        }
        let mut doc = Document::new(
            DocumentSource::File {
                thread: source,
                original_path,
                cloud_root,
            },
            path,
            backend_id,
            target,
            State::Loading(Instant::now(), /*position*/ None),
            access,
        );
        doc.subscribe(request, parent, server, tx);
        pane.documents.insert(request, doc);
        pane.add_document_tab(request);
        Some(request)
    }

    pub(super) fn refresh_visible_snapshot(&mut self, server: &AppServerSession) {
        let tx = self.document_event_sender(server);
        if let Some(parent) = self.sidebar_parent()
            && let Some(pane) = self.threads.sidebars.get_mut(&Some(parent))
            && let Some(SidebarContent::Document(id)) = pane.visible_content()
            && let Some(doc) = pane.documents.get_mut(&id)
            && doc.backend == server.backend_id()
            && ((doc.is_cloud_file() && !matches!(doc.state, State::Loading(..)))
                || matches!(doc.state, State::Directory(_))
                || doc
                    .watch
                    .as_ref()
                    .is_some_and(watch::Subscription::folder_complete))
        {
            if doc.is_cloud_file() {
                // Keep the reading position, but hide the bytes until access is rechecked.
                doc.state = State::Loading(Instant::now(), doc.position());
            }
            doc.subscribe(id, parent, server, tx);
        }
    }

    pub(super) async fn handle_document_input(
        &mut self,
        tui: &mut tui::Tui,
        server: &mut AppServerSession,
        event: &TuiEvent,
    ) -> bool {
        let focused = self.panel_focus() == Some(PaneFocus::Sidebar);
        let panel = self.conversation_frame.panel_area();
        let parent = self.sidebar_parent();
        let Some(pane) = self.threads.sidebars.get_mut(&parent) else {
            return false;
        };
        let Some(SidebarContent::Document(id)) = pane.visible_content() else {
            return false;
        };
        if let TuiEvent::Mouse(mouse) = event
            && mouse.kind == MouseEventKind::Moved
        {
            if let Some(Document {
                state: State::Ready { view, cells, .. },
                path_actions,
                ..
            }) = pane.documents.get_mut(&id)
                && path_actions.scroll.is_none()
                && view.handle_mouse(*mouse, cells).is_some()
            {
                tui.frame_requester().schedule_frame();
            }
            return false;
        }
        let action = match event {
            TuiEvent::Key(key) if focused => {
                if key.kind == KeyEventKind::Release {
                    return true;
                }
                let Some(doc) = pane.documents.get_mut(&id) else {
                    return true;
                };
                if doc.backend != server.backend_id() {
                    return true;
                }
                let escape = crate::key_hint::plain(KeyCode::Esc).is_press(*key);
                if doc.directory().is_none()
                    && key.kind != KeyEventKind::Press
                    && (escape || key.code == KeyCode::Enter)
                {
                    return true;
                }
                if escape && doc.path_actions.desktop.cancel() {
                    tui.frame_requester().schedule_frame();
                    return true;
                }
                if doc.path_actions.scroll.is_some() {
                    let list = &self.keymap.list;
                    if escape || list.cancel.is_pressed(*key) {
                        doc.path_actions.dismiss();
                    } else if let Some(action) = FileAction::path_key(*key) {
                        self.handle_file_action(tui, server, action);
                        return true;
                    } else if let Some(panel) = panel
                        && let Some(action) = list.vertical_action_for(*key)
                    {
                        doc.path_actions.scroll_path(panel, &doc.path, action);
                    }
                    tui.frame_requester().schedule_frame();
                    return true;
                }
                if crate::key_hint::plain(KeyCode::Enter).is_press(*key)
                    && let Some(parent) = parent
                    && doc.opens_live_on_enter()
                {
                    doc.access = DocumentAccess::User;
                    if matches!(doc.state, State::Failed { .. }) {
                        doc.state = State::Loading(Instant::now(), /*position*/ None);
                    }
                    doc.subscribe(id, parent, server, self.app_event_tx.clone());
                    remember_file(&mut pane.opened_files, &doc.path);
                    tui.frame_requester().schedule_frame();
                    return true;
                }
                let path_actions_available = doc.path_actions_available();
                if path_actions_available
                    && let Some(action) = doc.path_actions.desktop_key(*key, &self.keymap)
                {
                    self.handle_file_action(tui, server, action);
                    return true;
                }
                if let State::Directory(directory) = &mut doc.state
                    && let Some(action) = self.keymap.list.action_for(*key)
                {
                    directory.navigate(action);
                    None
                } else if let State::Ready {
                    view,
                    cells,
                    target,
                    ..
                } = &mut doc.state
                {
                    if escape && view.has_active_interaction() && !view.is_select_mode() {
                        view.cancel_search();
                        view.end_selection(cells);
                        None
                    } else if escape && doc.link.take().is_some() {
                        None
                    } else if escape && !view.has_active_interaction() && target.take().is_some() {
                        doc.highlight_dismissed = true;
                        None
                    } else if !view.is_search_editing()
                        && (self.keymap.app.find_transcript.is_pressed(*key)
                            || self.keymap.pager.find.is_pressed(*key))
                    {
                        view.begin_search();
                        doc.link = None;
                        None
                    } else if !view.is_select_mode()
                        && self.keymap.app.select_transcript.is_pressed(*key)
                    {
                        view.begin_select_mode(cells);
                        doc.link = None;
                        None
                    } else if !view.has_active_interaction()
                        && view.navigate_pager(*key, cells, &self.keymap.pager)
                    {
                        doc.link = None;
                        Some(ViewAction::Changed)
                    } else if view.document_links
                        && !view.has_active_interaction()
                        && let (code @ (KeyCode::Tab | KeyCode::BackTab), KeyModifiers::NONE) =
                            crate::key_hint::normalize_key_parts(key.code, key.modifiers)
                    {
                        let forward = code == KeyCode::Tab;
                        doc.link = view.cycle_document_link(cells, doc.link, forward);
                        None
                    } else if crate::key_hint::plain(KeyCode::Enter).is_press(*key)
                        && let Some(index) = doc.link.take()
                    {
                        view.document_link(cells, index).map(ViewAction::from)
                    } else if path_actions_available {
                        if let Some(action) = FileAction::path_key(*key) {
                            self.handle_file_action(tui, server, action);
                            return true;
                        }
                        None
                    } else {
                        doc.link = None;
                        if view.has_active_interaction() {
                            view.handle_key(*key, cells).or_else(|| {
                                view.navigate_pager(*key, cells, &self.keymap.pager)
                                    .then_some(ViewAction::Changed)
                            })
                        } else {
                            None
                        }
                    }
                } else {
                    if path_actions_available && let Some(action) = FileAction::path_key(*key) {
                        self.handle_file_action(tui, server, action);
                        return true;
                    }
                    None
                }
            }
            TuiEvent::Paste(text) if focused => {
                if let Some(Document {
                    state: State::Ready { view, .. },
                    path_actions,
                    ..
                }) = pane.documents.get_mut(&id)
                    && path_actions.scroll.is_none()
                {
                    view.paste_search(text);
                }
                None
            }
            TuiEvent::Mouse(mouse) if mouse.kind != MouseEventKind::Moved => {
                let inside =
                    panel.is_some_and(|area| area.contains(Position::new(mouse.column, mouse.row)));
                if mouse.kind == MouseEventKind::Down(MouseButton::Left) {
                    pane.show(
                        SidebarContent::Document(id),
                        if inside {
                            PaneFocus::Sidebar
                        } else {
                            PaneFocus::Main
                        },
                    );
                }
                let selection_motion = matches!(
                    mouse.kind,
                    MouseEventKind::Drag(MouseButton::Left) | MouseEventKind::Up(MouseButton::Left)
                );
                if (selection_motion && !focused) || (!selection_motion && !inside) {
                    return false;
                }
                let Some(doc) = pane.documents.get_mut(&id) else {
                    return true;
                };
                if doc.path_actions.scroll.is_some() {
                    let action = match mouse.kind {
                        MouseEventKind::ScrollUp => Some(crate::keymap::ListAction::MoveUp),
                        MouseEventKind::ScrollDown => Some(crate::keymap::ListAction::MoveDown),
                        _ => None,
                    };
                    if let (Some(panel), Some(action)) = (panel, action) {
                        doc.path_actions.scroll_path(panel, &doc.path, action);
                    }
                    None
                } else if let State::Directory(directory) = &mut doc.state {
                    match mouse.kind {
                        MouseEventKind::ScrollUp => directory.wheel(/*delta*/ -3),
                        MouseEventKind::ScrollDown => directory.wheel(/*delta*/ 3),
                        _ => {}
                    }
                    None
                } else if let State::Ready { view, cells, .. } = &mut doc.state {
                    doc.link = None;
                    let thread_view = self.thread_views.current();
                    view.mouse_scroll_speed = thread_view.transcript_view.mouse_scroll_speed;
                    view.copy_on_select = thread_view.transcript_view.copy_on_select;
                    view.copy_on_select_clear_selection =
                        thread_view.transcript_view.copy_on_select_clear_selection;
                    view.primary_selection = thread_view.transcript_view.primary_selection;
                    let mut mouse = *mouse;
                    if matches!(
                        mouse.kind,
                        MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                    ) {
                        mouse.column = mouse.column.max(view.remaining_area().x);
                    }
                    view.handle_mouse(mouse, cells)
                } else {
                    None
                }
            }
            _ => return false,
        };
        match action {
            Some(ViewAction::OpenDocument(link)) => {
                if let Some(doc) = pane.documents.get(&id)
                    && let DocumentSource::File {
                        thread: source,
                        ref cloud_root,
                        ..
                    } = doc.source
                    && let Some(parent) = doc.path.parent()
                {
                    let target = link.target();
                    let original = AppServerPath::from_app_server(link.path);
                    let result = match crate::app_server_session::fs::resolve_preview_path(
                        &original, &parent,
                    ) {
                        Ok(path) => {
                            let original_path =
                                AppServerPath::from_app_server(path.inferred_native_path_string());
                            let resolved = ResolvedDocument {
                                path,
                                cloud_root: cloud_root.clone(),
                            };
                            self.open_resolved_document(
                                tui,
                                server,
                                source,
                                original_path,
                                resolved,
                                target,
                                /*focus*/ true,
                            )
                            .await
                        }
                        Err(error) => Err(error),
                    };
                    if let Err(error) = result {
                        self.chat_widget.add_error_message(error.to_string());
                    }
                }
            }
            Some(ViewAction::OpenLink(url)) => {
                if let Some(url) = crate::terminal_hyperlinks::web_destination(&url) {
                    self.open_url_in_browser(url);
                }
            }
            Some(action) => {
                if let Some((view, cells)) = pane.documents.get_mut(&id).and_then(Document::reader)
                    && let Some((count, result)) = view.copy_action(
                        tui,
                        cells,
                        &action,
                        crate::clipboard_copy::CopyFormat::Markdown,
                    )
                {
                    view.show_copy_feedback(&result, count);
                }
            }
            None => {}
        }
        tui.frame_requester().schedule_frame();
        true
    }
}

#[cfg(test)]
#[path = "sidebar_document_tests.rs"]
mod tests;

#[cfg(all(test, windows))]
#[path = "sidebar_windows_preview_tests.rs"]
mod windows_preview_tests;
