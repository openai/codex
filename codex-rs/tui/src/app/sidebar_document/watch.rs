//! List local folders and read Cloud snapshots once per visit. Other file tabs stay live.

use super::AppEvent;
use super::AppEventSender;
use super::AppServerPath;
use super::AppServerSession;
use super::Document;
use super::PreviewTarget;
use super::ThreadId;
use crate::app_server_session::fs::AppServerFileSystem;
use crate::app_server_session::fs::PreviewUnavailable;
#[cfg(windows)]
use crate::app_server_session::fs::windows_preview::PreviewError;
#[cfg(windows)]
use crate::app_server_session::fs::windows_preview::WindowsPreview;
use crate::sidebar_file::LocalFile;
use crate::sidebar_image::DocumentContent;
use cap_fs_ext::MetadataExt;
use codex_utils_path_uri::PathUri;
use color_eyre::Result;
use color_eyre::eyre::ensure;
use std::time::Duration;
use tokio::sync::watch;
use tokio::time::Instant;
use tokio::time::timeout;
use tokio::time::timeout_at;

const FOLDER_TIMEOUT: Duration = Duration::from_secs(3);

pub(in crate::app) struct Subscription {
    pub(in crate::app) request: uuid::Uuid,
    pub(in crate::app) refresh: watch::Sender<()>,
    status: watch::Receiver<Status>,
}

enum Status {
    Reading,
    FolderComplete,
    Listed {
        // A live descriptor prevents Linux from recycling the inode of a deleted
        // directory while this tab can still open it on the desktop.
        _directory: cap_std::fs::Dir,
    },
    SymlinkTarget(uuid::Uuid, PathUri),
}

impl Subscription {
    pub(super) fn folder_complete(&self) -> bool {
        matches!(
            *self.status.borrow(),
            Status::FolderComplete | Status::Listed { .. }
        )
    }

    pub(in crate::app) fn changed(
        &self,
        request: uuid::Uuid,
        path: &PathUri,
        changed: &[codex_utils_absolute_path::AbsolutePathBuf],
    ) -> bool {
        let status = self.status.borrow();
        let watched = match &*status {
            Status::SymlinkTarget(id, target) if request == *id => target,
            _ if request == self.request => path,
            _ => return false,
        };
        changed
            .iter()
            .any(|p| watched.starts_with(&PathUri::from_abs_path(p)))
    }
}

// A stuck mount must not block the TUI or keep its runtime alive at shutdown.
async fn folder_io<T: Send + 'static>(
    reader: &AppServerSession,
    read: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    let permit = reader
        .folder_reads
        .clone()
        .try_acquire_owned()
        .map_err(|_| PreviewUnavailable::Busy)?;
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new().spawn(move || {
        let result = read();
        drop(permit);
        let _ = tx.send(result);
    })?;
    rx.await?
}

fn read_directory(
    path: &std::path::Path,
    pending: watch::Receiver<()>,
) -> Result<(Status, DocumentContent)> {
    #[cfg(windows)]
    let (dir, _parents) =
        LocalFile::pin_directory(path).ok_or(PreviewUnavailable::TargetChanged)?;
    #[cfg(not(windows))]
    let dir = cap_std::fs::Dir::open_ambient_dir(path, cap_std::ambient_authority())?;
    let meta = dir.dir_metadata()?;
    ensure!(meta.ino() != 0, PreviewUnavailable::TargetChanged);
    let mut entries = Vec::new();
    let mut bytes = 0;
    for (index, entry) in dir.entries()?.enumerate() {
        pending.has_changed()?;
        ensure!(index < 2048, PreviewUnavailable::DirectoryTooLarge);
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        bytes += name.len();
        ensure!(bytes <= 1024 * 1024, PreviewUnavailable::DirectoryTooLarge);
        let Ok(mut kind) = entry.file_type() else {
            continue;
        };
        if !cfg!(windows) && kind.is_symlink() {
            let Ok(target) = std::fs::metadata(path.join(&name)) else {
                continue;
            };
            kind = cap_std::fs::Metadata::from_just_metadata(target).file_type();
        }
        if (kind.is_file() || kind.is_dir()) && !name.chars().any(char::is_control) {
            entries.push((kind.is_file(), name));
        }
    }
    entries.sort_unstable();
    let status = if cfg!(target_os = "linux") {
        Status::Listed { _directory: dir }
    } else {
        Status::FolderComplete
    };
    Ok((
        status,
        DocumentContent::Directory((meta.dev(), meta.ino()), entries),
    ))
}

// Watch the parent so an atomic save does not lose the subscription.
async fn watch_parent(fs: &AppServerFileSystem, path: &PathUri, id: uuid::Uuid) -> Result<()> {
    let parent = path.parent().ok_or(PreviewUnavailable::TargetChanged)?;
    fs.watch_document(
        &AppServerPath::from_app_server(parent.inferred_native_path_string()),
        id,
    )
    .await
}

async fn unwatch_target(fs: &AppServerFileSystem, status: &watch::Sender<Status>) {
    if let Status::SymlinkTarget(id, _) = status.send_replace(Status::Reading) {
        fs.unwatch_document(id).await;
    }
}

// The resolved path is only for notifications. Reads and desktop actions keep using
// the original path and identity checks. Re-resolve when the alias itself changes.
async fn watch_symlink(
    reader: &AppServerSession,
    path: &PathUri,
    status: &watch::Sender<Status>,
) -> Result<()> {
    let local = path.to_abs_path()?;
    let resolve = folder_io(reader, move || {
        if !std::fs::symlink_metadata(&local)?.is_symlink() {
            return Ok(None);
        }
        Ok(Some(PathUri::from_host_native_path(
            std::fs::canonicalize(local)?,
        )?))
    });
    let target = timeout(FOLDER_TIMEOUT, resolve).await??;
    if matches!(&*status.borrow(), Status::SymlinkTarget(_, old) if Some(old) == target.as_ref()) {
        return Ok(());
    }
    let fs = reader.file_system();
    unwatch_target(&fs, status).await;
    if let Some(target) = target {
        let id = uuid::Uuid::new_v4();
        status.send_replace(Status::SymlinkTarget(id, target.clone()));
        if let Err(error) = watch_parent(&fs, &target, id).await {
            status.send_replace(Status::Reading);
            return Err(error);
        }
    }
    Ok(())
}

impl Document {
    pub(in crate::app) fn subscribe(
        &mut self,
        tab: uuid::Uuid,
        parent: ThreadId,
        server: &AppServerSession,
        tx: AppEventSender,
    ) {
        self.path_actions.set_local_file(/*file*/ None);
        if !matches!(self.access, super::DocumentAccess::User) {
            return;
        }
        let reader = server.request_view();
        let backend_id = self.backend;
        let super::DocumentSource::File {
            thread: source,
            ref original_path,
            ref cloud_root,
        } = self.source
        else {
            return;
        };
        if let super::State::Directory(directory) = &mut self.state {
            directory.loading = true;
        }
        let path = self.path.clone();
        let cloud_root = cloud_root.clone();
        let original_path = original_path.clone();
        let target = self.target;
        let location = target.location();
        // Only the tab knows when a decoded preview has passed source limits and
        // actually been accepted. Queued refreshes must keep checking until then.
        let row_parent = self.row_parent.as_ref().map(std::sync::Arc::downgrade);
        let listed_parent = move || row_parent.as_ref()?.upgrade().map(|identity| *identity);
        let request = uuid::Uuid::new_v4();
        let (refresh, mut changes) = watch::channel(());
        let (status, state) = watch::channel(Status::Reading);
        self.watch = Some(Subscription {
            request,
            refresh,
            status: state,
        });
        tokio::spawn(async move {
            let fs = reader.file_system();
            let windows_files = reader.supports_local_windows_file_tabs();
            #[cfg(windows)]
            let preview = WindowsPreview::new(changes.clone());
            let read_file = || async {
                let local_file = if windows_files || reader.can_use_local_desktop() {
                    LocalFile::inspect(&path).await
                } else {
                    None
                };
                let result = async {
                    #[cfg(windows)]
                    if windows_files {
                        let bytes = preview
                            .read(&reader, source, &original_path, &path, local_file)
                            .await?;
                        return super::decode_document(bytes, &path, location).await;
                    }
                    let bytes = reader
                        .read_preview_file(source, &original_path, &path)
                        .await?;
                    super::decode_document(bytes, &path, location).await
                }
                .await;
                let verified = fs
                    .verified_file(source, &original_path, &path, local_file)
                    .await;
                let result = if windows_files && result.is_ok() && verified != local_file {
                    Err(color_eyre::eyre::eyre!("File changed. Reopen preview."))
                } else {
                    result
                };
                (verified, result)
            };
            let publish = |local_file: Option<LocalFile>, result| {
                // Keep the identity for Windows polling without offering desktop actions.
                #[cfg(windows)]
                let local_file = local_file.filter(|_| {
                    reader.can_use_local_desktop() && LocalFile::supports_explorer(&path)
                });
                tx.send(AppEvent::SidebarDocumentLoaded {
                    backend_id,
                    parent,
                    tab,
                    request,
                    local_file,
                    result,
                });
            };

            if let Some(root) = cloud_root {
                let snapshot = async {
                    ensure!(
                        target != PreviewTarget::Folder,
                        PreviewUnavailable::RemoteDirectory
                    );
                    let bytes = fs.read_cloud_preview(&root, &path).await?;
                    super::decode_document(bytes, &path, location).await
                };
                tokio::select! {
                    _ = changes.changed() => {},
                    result = snapshot => publish(/*local_file*/ None, result),
                }
                return;
            }

            let check_parent = async || {
                let Some(expected) = listed_parent() else {
                    return Ok(None);
                };
                let parent = path
                    .to_abs_path()?
                    .parent()
                    .ok_or(PreviewUnavailable::TargetChanged)?;
                folder_io(&reader, move || {
                    #[cfg(windows)]
                    {
                        let handles = LocalFile::folder(expected)
                            .pin_path(&parent)
                            .ok_or(PreviewUnavailable::TargetChanged)?;
                        Ok(Some(handles))
                    }
                    #[cfg(not(windows))]
                    {
                        let meta =
                            cap_std::fs::Metadata::from_just_metadata(std::fs::metadata(parent)?);
                        ensure!(
                            (meta.dev(), meta.ino()) == expected,
                            PreviewUnavailable::TargetChanged
                        );
                        Ok(Some(()))
                    }
                })
                .await
            };
            let check_row = async || {
                timeout(FOLDER_TIMEOUT, check_parent())
                    .await
                    .map_err(|_| PreviewUnavailable::Busy)?
            };
            let load = || async {
                // Windows polls without a parent watch. Retry busy parent checks
                // with the file read instead of ending the subscription.
                #[cfg(windows)]
                if windows_files {
                    return match check_row().await {
                        Ok(_parent) => read_file().await,
                        Err(error) => (None, Err(error)),
                    };
                }
                let loaded = read_file().await;
                // A changed parent also invalidates desktop actions on a failed decode.
                if let Err(error) = check_row().await {
                    return (None, Err(error));
                }
                loaded
            };
            let mut probe_busy = false;
            let folder = async {
                let explicit = target == PreviewTarget::Folder;
                if matches!(target, PreviewTarget::File(_))
                    && (windows_files || listed_parent().is_none())
                {
                    return Ok(None);
                }
                if reader.uses_remote_workspace() {
                    ensure!(!explicit, PreviewUnavailable::RemoteDirectory);
                    return Ok(None);
                }
                let local = path.to_abs_path()?;
                let deadline = Instant::now() + FOLDER_TIMEOUT;
                if target == PreviewTarget::Unknown {
                    // Only a positive probe can divert a plain link from the live file reader.
                    let target = local.clone();
                    #[cfg(windows)]
                    let probe = folder_io(&reader, move || Ok(LocalFile::is_directory(&target)));
                    #[cfg(not(windows))]
                    let probe = folder_io(&reader, move || Ok(target.is_dir()));
                    match timeout_at(deadline, probe).await {
                        Ok(Ok(true)) => {}
                        Ok(Ok(false)) => return Ok(None),
                        _ => {
                            probe_busy = true;
                            return Ok(None);
                        }
                    }
                }
                timeout_at(deadline, async {
                    // Hold the Windows handles across both workspace lookups and the child read.
                    let parent = check_parent().await?;
                    if parent.is_some() && !explicit {
                        return Ok(None);
                    }
                    #[cfg(windows)]
                    let cwd = {
                        ensure!(windows_files, PreviewUnavailable::Windows);
                        WindowsPreview::checked_workspace(&fs, source, &original_path, &path)
                            .await?
                    };
                    #[cfg(not(windows))]
                    let cwd = fs
                        .checked_preview_workspace(source, &original_path, &path)
                        .await?;
                    let pending = changes.clone();
                    let content =
                        folder_io(&reader, move || read_directory(&local, pending)).await?;
                    ensure!(
                        crate::app_server_session::fs::same_document_path(
                            &fs.preview_workspace(source).await?,
                            &cwd
                        ),
                        PreviewUnavailable::TargetChanged
                    );
                    #[cfg(not(windows))]
                    let _ = check_parent().await?;
                    Ok(Some(content))
                })
                .await
                .map_err(|_| PreviewUnavailable::Busy)?
            };
            if let Some(result) = folder.await.transpose() {
                let (complete, folder, result) = match result {
                    Ok((complete, content @ DocumentContent::Directory(identity, _)))
                        if reader.can_use_local_desktop() =>
                    {
                        (complete, Some(LocalFile::folder(identity)), Ok(content))
                    }
                    other => (
                        Status::FolderComplete,
                        None,
                        other.map(|(_, content)| content),
                    ),
                };
                // A timed-out worker can still hold a cancellation receiver.
                status.send_replace(complete);
                publish(folder, result);
                return;
            }
            // Do not register a path-based server watch through an unchecked junction.
            #[cfg(windows)]
            if windows_files {
                if probe_busy {
                    // Keep polling files, but retry folder detection if the tab is revisited.
                    status.send_replace(Status::FolderComplete);
                }
                poll_windows_file(&path, &mut changes, &preview, load, publish).await;
                return;
            }
            if changes.has_changed().is_err() {
                return;
            }
            // Register before reading so an edit during the read cannot be missed.
            let watched = watch_parent(&fs, &path, request).await.is_ok();
            while changes.has_changed().is_ok() {
                // A slow optional probe must not make the file reader wait a second time.
                let poll = !watched
                    || probe_busy
                    || (!reader.uses_remote_workspace()
                        && watch_symlink(&reader, &path, &status).await.is_err());
                probe_busy = false;
                let (file, result) = load().await;
                // A busy parent check can recover without a filesystem change.
                let retry = result
                    .as_ref()
                    .is_err_and(|e| matches!(e.downcast_ref(), Some(PreviewUnavailable::Busy)));
                if retry && target == PreviewTarget::Unknown {
                    // The local daemon identified a folder after the optional probe timed out.
                    // Let the next visit run folder detection again instead of retrying a file read.
                    unwatch_target(&fs, &status).await;
                    status.send_replace(Status::FolderComplete);
                    publish(file, result);
                    break;
                }
                publish(file, result);
                tokio::select! {
                    result = changes.changed() => if result.is_err() { break; },
                    // Older servers can read a file without supporting fs/watch.
                    _ = tokio::time::sleep(Duration::from_secs(3)), if poll || retry => {}
                }
            }
            if matches!(*status.borrow(), Status::SymlinkTarget(..)) {
                unwatch_target(&fs, &status).await;
            }
            if watched {
                fs.unwatch_document(request).await;
            }
        });
    }
}

// Watch identity after a successful or permanent result. A transient error
// needs a retry even if the metadata has not changed.
#[cfg(windows)]
pub(super) async fn poll_windows_file<F>(
    path: &codex_utils_path_uri::PathUri,
    changes: &mut watch::Receiver<()>,
    preview: &WindowsPreview,
    load: impl Fn() -> F,
    publish: impl Fn(Option<LocalFile>, color_eyre::Result<DocumentContent>),
) where
    F: Future<Output = (Option<LocalFile>, color_eyre::Result<DocumentContent>)>,
{
    use std::time::Duration;

    let mut before = None;
    let mut retry = true;
    while changes.has_changed().is_ok() {
        if preview.can_start() && (retry || LocalFile::inspect(path).await != before) {
            if changes.has_changed().is_err() {
                return;
            }
            // Include initial inspection, workspace checks and final desktop
            // verification in one deadline. A timeout grants no desktop actions.
            let (file, result) = tokio::time::timeout(Duration::from_secs(5), load())
                .await
                .unwrap_or_else(|_| (None, Err(PreviewError::Timeout.into())));
            if changes.has_changed().is_err() {
                return;
            }
            retry = result.as_ref().is_err_and(|err| {
                matches!(
                    err.downcast_ref::<PreviewError>(),
                    Some(PreviewError::Timeout | PreviewError::Temporary)
                ) || matches!(
                    err.downcast_ref::<PreviewUnavailable>(),
                    Some(PreviewUnavailable::Busy)
                )
            });
            before = file;
            publish(file, result);
        }
        tokio::select! {
            changed = changes.changed() => {
                if changed.is_err() {
                    return;
                }
                retry = true;
            }
            _ = tokio::time::sleep(Duration::from_secs(3)) => {}
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
#[path = "watch_tests.rs"]
mod tests;
