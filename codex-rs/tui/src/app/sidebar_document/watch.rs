//! One subscription per open tab. Dropping or replacing its sender releases the server watch.

use super::AppEvent;
use super::AppEventSender;
use super::AppServerPath;
use super::AppServerSession;
use super::Document;
use super::ThreadId;
#[cfg(windows)]
use crate::app_server_session::fs::windows_preview::PreviewError;
#[cfg(windows)]
use crate::app_server_session::fs::windows_preview::WindowsPreview;
use crate::sidebar_file::LocalFile;
#[cfg(windows)]
use crate::sidebar_image::DocumentContent;
use tokio::sync::watch;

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
        } = self.source
        else {
            return;
        };
        let path = self.path.clone();
        let original_path = original_path.clone();
        let location = self.location;
        let request = uuid::Uuid::new_v4();
        let (refresh, mut changes) = watch::channel(());
        self.watch = Some((request, refresh));
        tokio::spawn(async move {
            let fs = reader.file_system();
            let windows_files = reader.supports_local_windows_file_tabs();
            #[cfg(windows)]
            let preview = WindowsPreview::new(changes.clone());
            let load = || async {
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
                    let bytes = fs.read_preview_file(source, &original_path, &path).await?;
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
                let local_file = local_file.filter(|_| reader.can_use_local_desktop());
                tx.send(AppEvent::SidebarDocumentLoaded {
                    backend_id,
                    parent,
                    tab,
                    request,
                    local_file,
                    result,
                });
            };

            // Do not register a path-based server watch through an unchecked junction.
            // Compare the same Windows identity used to guard the read.
            #[cfg(windows)]
            if windows_files {
                poll_windows_file(&path, &mut changes, &preview, load, publish).await;
                return;
            }

            // Watch the parent so replacing the file atomically doesn't lose our subscription.
            // Register before reading so edits between the initial read and registration can't be missed.
            let watched = if let Some(dir) = path.parent() {
                let dir = AppServerPath::from_app_server(dir.inferred_native_path_string());
                fs.watch_document(&dir, request).await.is_ok()
            } else {
                false
            };
            while changes.has_changed().is_ok() {
                let (file, result) = load().await;
                publish(file, result);
                tokio::select! {
                    result = changes.changed() => if result.is_err() { break; },
                    // Older servers can read a file without supporting fs/watch.
                    _ = tokio::time::sleep(std::time::Duration::from_secs(3)), if !watched => {}
                }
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
            retry = matches!(
                result
                    .as_ref()
                    .err()
                    .and_then(|err| err.downcast_ref::<PreviewError>()),
                Some(PreviewError::Timeout | PreviewError::Temporary)
            );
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
