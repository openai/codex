//! Native Rex resolves file links against the pane's host. Keep those links out of
//! Markdown and scrollback: only the visible conversation has a live workspace.
use super::App;
#[cfg(unix)]
use crate::app_server_session::AppServerSession;
use crate::app_server_session::fs::AppServerFileSystem;
use crate::app_server_session::fs::resolve_preview_path;
use crate::backend_id::BackendId;
use crate::backend_id::ThreadKey;
use crate::sidebar_file::LocalFile;
#[cfg(unix)]
use crate::sidebar_image::SidebarImage;
use crate::terminal_hyperlinks::SAFE_WORKSPACE_EXTENSIONS;
use crate::terminal_hyperlinks::mark_hyperlink_cells;
use crate::tui::FrameRequester;
use cap_fs_ext::DirExt;
#[cfg(unix)]
use cap_fs_ext::FollowSymlinks;
#[cfg(unix)]
use cap_fs_ext::OpenOptionsFollowExt;
use cap_std::fs::Dir;
#[cfg(unix)]
use cap_std::fs::OpenOptions;
use codex_app_server_client::AppServerPath;
use codex_utils_path_uri::PathUri;
use ratatui::buffer::Buffer;
use std::collections::HashMap;
#[cfg(unix)]
use std::io::Read;
use std::path::Path;
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;
use tokio::sync::Semaphore;
use tokio::sync::watch;
use url::Url;
use uuid::Uuid;

// Bound both speculative reads and watches. Plain clicks remain available for every link.
const MAX_FILES: usize = 16;
#[cfg(unix)]
const MAX_BYTES: u64 = 8 << 20;

#[derive(Default)]
pub(super) struct RexLinks {
    scope: Option<Arc<Workspace>>,
    visible: HashMap<PathUri, Link>,
    decoder: Option<Arc<Semaphore>>,
}

struct Link {
    id: Uuid,
    target: watch::Receiver<Option<Url>>,
}

// Keep the original directory alive across redraws, watch replacement and settings
// updates. A path that now names a different directory must never authorize reads.
struct Workspace {
    key: ThreadKey,
    cwd: PathUri,
    frames: FrameRequester,
    root: OnceLock<Dir>,
}

impl Workspace {
    // Only called on a blocking worker after thread/read confirms a local workspace.
    fn parent(&self, path: &Path) -> Option<Dir> {
        use super::transcript_export::open_directory_nofollow;
        use cap_fs_ext::MetadataExt;

        let cwd = self.cwd.to_path_buf();
        let relative = path.strip_prefix(&cwd).ok()?;
        // A failed open must not poison the scope. Pin only the first successful handle.
        let directory = open_directory_nofollow(&cwd).ok()?;
        let current = directory.dir_metadata().ok()?;
        let root = self.root.get_or_init(|| directory);
        let pinned = root.dir_metadata().ok()?;
        if (pinned.dev(), pinned.ino()) != (current.dev(), current.ino()) {
            return None;
        }
        let mut dir = root.try_clone().ok()?;
        for component in relative.parent()?.iter() {
            dir = dir.open_dir_nofollow(component).ok()?;
        }
        Some(dir)
    }
}

impl RexLinks {
    pub(super) fn retire(&mut self, matches: impl FnOnce(ThreadKey) -> bool) {
        if let Some(scope) = &self.scope
            && matches(scope.key)
            && !self.visible.is_empty()
        {
            self.visible.clear();
            scope.frames.schedule_frame();
        }
    }

    pub(super) fn backend_changed(&mut self, owner: BackendId) {
        self.retire(|key| key.backend_id == owner);
    }

    pub(super) fn invalidate(
        &mut self,
        id: Uuid,
        paths: &[codex_utils_absolute_path::AbsolutePathBuf],
    ) -> bool {
        let count = self.visible.len();
        self.visible.retain(|path, link| {
            link.id != id
                || !paths
                    .iter()
                    .any(|changed| path.starts_with(&PathUri::from_abs_path(changed)))
        });
        self.visible.len() != count
    }
}

impl App {
    pub(super) fn paint_rex_links(
        &mut self,
        buf: &mut Buffer,
        frames: &FrameRequester,
        available: bool,
    ) {
        let source = self.thread_views.current_key().filter(|key| {
            available
                && !self.conversation_frame.panel_covers_transcript()
                && cfg!(unix)
                && self.transcript_view.document_links
                && !self.transcript_view.has_active_interaction()
                && !self.app_server_target.uses_remote_workspace()
                && !self.reconnect.offline
                && self.pending_thread_switch_resets == 0
                && key.backend_id == self.selected_backend_id()
                && crate::terminal_capabilities::supports_rex_file_links()
        });
        let Some((key, handle)) = source.and_then(|key| {
            let handle = self.backend_registry.request_handle(key.backend_id)?;
            (handle.platform_os() == Some(std::env::consts::OS)).then_some((key, handle))
        }) else {
            self.backend_registry.rex_links.visible.clear();
            return;
        };
        let view = self.thread_views.current();
        let cwd = view.chat_widget.session_cwd();
        let links = &mut self.backend_registry.rex_links;
        if links
            .scope
            .as_ref()
            .is_some_and(|scope| scope.key != key || &scope.cwd != cwd)
        {
            links.visible.clear();
            links.scope = None;
        }
        let mut previous = std::mem::take(&mut links.visible);
        for (area, destination) in view.transcript_view.visible_document_links() {
            let Some(path) = candidate(cwd, destination) else {
                continue;
            };
            if !links.visible.contains_key(&path) {
                if links.visible.len() >= MAX_FILES {
                    continue;
                }
                let link = previous.remove(&path).unwrap_or_else(|| {
                    let workspace = links.scope.get_or_insert_with(|| {
                        Arc::new(Workspace {
                            key,
                            cwd: cwd.clone(),
                            frames: frames.clone(),
                            root: OnceLock::new(),
                        })
                    });
                    let decoder = links
                        .decoder
                        .get_or_insert_with(|| Arc::new(Semaphore::new(1)));
                    let (tx, target) = watch::channel(None);
                    let id = Uuid::new_v4();
                    let task = Validation {
                        fs: AppServerFileSystem {
                            request_handle: handle.clone(),
                        },
                        workspace: Arc::clone(workspace),
                        path: path.clone(),
                        id,
                        decoder: Arc::clone(decoder),
                    };
                    tokio::spawn(task.run(tx));
                    Link { id, target }
                });
                links.visible.insert(path.clone(), link);
            }
            if let Some(url) = links.visible[&path].target.borrow().as_ref() {
                mark_hyperlink_cells(buf, area, url.as_str());
            }
        }
    }
}

fn candidate(cwd: &PathUri, destination: &str) -> Option<PathUri> {
    if destination.contains(['\\', ':']) || destination.split('/').any(|part| part == "..") {
        return None;
    }
    let path =
        resolve_preview_path(&AppServerPath::from_app_server(destination.to_owned()), cwd).ok()?;
    let root = cwd.to_abs_path().ok()?;
    let file = path.to_abs_path().ok()?;
    let relative = file.as_path().strip_prefix(root.as_path()).ok()?;
    let name = relative.to_str()?;
    if name.len() > 512
        || name.chars().any(char::is_control)
        || relative
            .iter()
            .any(|part| part.to_string_lossy().starts_with('.'))
        || !(crate::sidebar_image::supports_path(name)
            || SAFE_WORKSPACE_EXTENSIONS.contains(&relative.extension()?.to_str()?))
    {
        return None;
    }
    Some(path)
}

struct Validation {
    fs: AppServerFileSystem,
    workspace: Arc<Workspace>,
    path: PathUri,
    id: Uuid,
    decoder: Arc<Semaphore>,
}

// A failed check leaves the version unverified. Only a definitive result may be cached.
#[derive(Debug, PartialEq, Eq)]
struct Retry;

impl Validation {
    async fn eligible(&self) -> Result<bool, Retry> {
        let cwd = self
            .fs
            .local_preview_workspace(self.workspace.key.thread_id)
            .await
            .map_err(|_| Retry)?;
        Ok(cwd.as_ref() == Some(&self.workspace.cwd))
    }

    async fn run(self, tx: watch::Sender<Option<Url>>) {
        let Some(parent) = self.path.parent() else {
            return;
        };
        let dir = AppServerPath::from_app_server(parent.inferred_native_path_string());
        // Debounce scrolling, then retry absent directories or failed watches only
        // while this path remains visible. Never publish without a live watch.
        let mut delay = Duration::from_millis(75);
        loop {
            tokio::select! {
                _ = tx.closed() => return,
                _ = tokio::time::sleep(delay) => {}
            }
            delay = (delay * 2).min(Duration::from_secs(3));
            let Ok(eligible) = self.eligible().await else {
                continue;
            };
            if !eligible || tx.is_closed() {
                return;
            }
            let workspace = Arc::clone(&self.workspace);
            let path = self.path.to_path_buf();
            let ready = tokio::task::spawn_blocking(move || workspace.parent(&path).is_some())
                .await
                .unwrap_or_default();
            if !ready || tx.is_closed() || self.fs.watch_document(&dir, self.id).await.is_err() {
                continue;
            }
            let result = tokio::select! {
                _ = tx.closed() => Ok(()),
                result = self.observe(&tx) => result,
            };
            self.fs.unwatch_document(self.id).await;
            // Retry incomplete checks with backoff, without retaining a stale file version.
            if result.is_ok() {
                return;
            }
        }
    }

    async fn observe(&self, tx: &watch::Sender<Option<Url>>) -> Result<(), Retry> {
        let mut previous = None;
        loop {
            let version = self.version().await;
            if version != previous {
                if tx.send_replace(None).is_some() {
                    self.workspace.frames.schedule_frame();
                }
                if let Some(identity) = version {
                    let Ok(permit) = Arc::clone(&self.decoder).acquire_owned().await else {
                        return Ok(());
                    };
                    if !self.eligible().await? || tx.is_closed() {
                        return Ok(());
                    }
                    let workspace = Arc::clone(&self.workspace);
                    let path = self.path.to_path_buf();
                    let sender = tx.clone();
                    let valid = tokio::task::spawn_blocking(move || {
                        let _permit = permit;
                        if sender.is_closed() {
                            return Err(Retry);
                        }
                        validate(&workspace, &path, identity)
                    })
                    .await
                    .map_err(|_| Retry)??;
                    if valid {
                        if !self.eligible().await? {
                            return Ok(());
                        }
                        if self.version().await != version {
                            return Err(Retry);
                        }
                        if tx.send(Some(self.path.to_url())).is_ok() {
                            self.workspace.frames.schedule_frame();
                        }
                    }
                }
                previous = version;
            }
            // Some hosts acknowledge watches without delivering all notifications.
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
    }

    #[cfg(not(unix))]
    async fn version(&self) -> Option<LocalFile> {
        None
    }

    #[cfg(unix)]
    async fn version(&self) -> Option<LocalFile> {
        let workspace = Arc::clone(&self.workspace);
        let path = self.path.to_path_buf();
        tokio::task::spawn_blocking(move || {
            let dir = workspace.parent(&path)?;
            let metadata = dir.symlink_metadata(path.file_name()?).ok()?;
            let identity = LocalFile::from_cap_metadata(&path, &metadata)?;
            identity.viewer?;
            Some(identity)
        })
        .await
        .ok()?
    }
}

// Unlike a sidebar click, painting a transcript isn't consent to follow a symlink or
// read an arbitrary path. Walk from the workspace handle, then check the open file.
#[cfg(unix)]
fn validate(workspace: &Workspace, path: &Path, identity: LocalFile) -> Result<bool, Retry> {
    if identity.viewer.is_none() {
        return Ok(false);
    }
    let dir = workspace.parent(path).ok_or(Retry)?;
    let name = path.file_name().ok_or(Retry)?;
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    use cap_std::fs::OpenOptionsExt;
    options.custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY);
    let file = dir.open_with(name, &options).map_err(|_| Retry)?.into_std();
    let metadata = file.metadata().map_err(|_| Retry)?;
    if LocalFile::from_metadata(path, &metadata) != Some(identity) {
        return Err(Retry);
    }
    if metadata.len() > MAX_BYTES {
        return Ok(false);
    }
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| Retry)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Ok(false);
    }
    if crate::sidebar_image::supports_path(name.to_str().ok_or(Retry)?) {
        Ok(SidebarImage::decode(&bytes).is_ok())
    } else {
        Ok(AppServerSession::preview_text(bytes).is_ok())
    }
}

// Rex transcript links require Unix file identity. On Windows only an
// explicit action in a file tab can hand the file to the desktop.
#[cfg(not(unix))]
fn validate(_workspace: &Workspace, _path: &Path, _identity: LocalFile) -> Result<bool, Retry> {
    Ok(false)
}

#[cfg(all(test, unix))]
#[path = "rex_links_tests.rs"]
mod tests;
