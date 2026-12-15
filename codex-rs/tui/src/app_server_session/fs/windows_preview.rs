//! One guarded Windows read per file tab. The UI can stop waiting before the
//! server replies. Only the read worker can release its handles and slot.

use super::AppServerPath;
use super::AppServerSession;
use super::LocalFile;
use super::MAX_SNAPSHOT_BYTES;
use super::PathUri;
use super::PreviewUnavailable;
use super::Result;
use super::ThreadId;
use super::resolve_preview_path;
use super::same_document_path;
use std::sync::Arc;
use tokio::sync::Semaphore;
use tokio::sync::watch;

#[derive(Debug, thiserror::Error)]
pub(crate) enum PreviewError {
    #[error("Preview timed out")]
    Timeout,
    #[error("Preview temporarily unavailable")]
    Temporary,
    #[error("File exceeds the 8 MiB preview limit")]
    TooLarge,
    #[error("File is outside the current workspace")]
    OutsideWorkspace,
}

pub(crate) struct WindowsPreview {
    tab: watch::Receiver<()>,
    slot: Arc<Semaphore>,
}

impl WindowsPreview {
    pub(crate) fn new(tab: watch::Receiver<()>) -> Self {
        Self {
            tab,
            slot: Arc::new(Semaphore::new(1)),
        }
    }

    pub(crate) fn can_start(&self) -> bool {
        self.tab.has_changed().is_ok() && self.slot.available_permits() != 0
    }

    pub(crate) async fn read(
        &self,
        server: &AppServerSession,
        source: ThreadId,
        original: &AppServerPath,
        path: &PathUri,
        file: Option<LocalFile>,
    ) -> Result<Vec<u8>> {
        color_eyre::eyre::ensure!(
            !server.uses_remote_workspace()
                && server.request_handle.platform_os() == Some("windows"),
            PreviewUnavailable::Windows
        );
        let file = file.ok_or(PreviewError::Temporary)?;
        color_eyre::eyre::ensure!(
            file.size_bytes() <= MAX_SNAPSHOT_BYTES,
            PreviewError::TooLarge
        );
        color_eyre::eyre::ensure!(file.viewer.is_some(), PreviewUnavailable::Binary);
        let fs = server.file_system();
        let workspace = fs
            .preview_workspace(source)
            .await
            .map_err(|_| PreviewError::Temporary)?;
        let native = path.to_abs_path()?;
        let root = workspace.to_abs_path()?;
        color_eyre::eyre::ensure!(
            native.as_path().starts_with(root.as_path())
                && same_document_path(&resolve_preview_path(original, &workspace)?, path),
            PreviewError::OutsideWorkspace
        );
        color_eyre::eyre::ensure!(self.can_start(), PreviewError::Temporary);
        let handles = file
            .pin_text_preview(path)
            .await
            .ok_or(PreviewError::Temporary)?;
        let request = AppServerPath::from_app_server(path.inferred_native_path_string());
        let bytes = self
            .read_pinned(handles, async move { fs.fs_read_file_path(&request).await })
            .await?;
        color_eyre::eyre::ensure!(
            bytes.len() as u64 <= MAX_SNAPSHOT_BYTES,
            PreviewError::TooLarge
        );
        let current = server
            .file_system()
            .preview_workspace(source)
            .await
            .map_err(|_| PreviewError::Temporary)?;
        color_eyre::eyre::ensure!(
            same_document_path(&current, &workspace),
            PreviewError::OutsideWorkspace
        );
        Ok(bytes)
    }

    pub(super) async fn read_pinned(
        &self,
        handles: Vec<std::fs::File>,
        read: impl Future<Output = Result<Vec<u8>>> + Send + 'static,
    ) -> Result<Vec<u8>> {
        let permit = Arc::clone(&self.slot)
            .try_acquire_owned()
            .map_err(|_| PreviewError::Temporary)?;
        let tab = self.tab.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let _handles = handles;
            // Closing a tab may cancel work up to dispatch. Dropping an accepted
            // fs/readFile future would not stop the server opening the path.
            color_eyre::eyre::ensure!(tab.has_changed().is_ok(), PreviewError::Temporary);
            read.await.map_err(|_| PreviewError::Temporary.into())
        })
        .await?
    }
}
