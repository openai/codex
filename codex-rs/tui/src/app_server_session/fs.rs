//! Filesystem requests and sidebar previews. Never read a remote path on the TUI host.

use super::AppServerSession;
use crate::sidebar_file::LocalFile;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use codex_app_server_client::AppServerPath;
use codex_app_server_client::AppServerRequestHandle;
use codex_app_server_client::TypedRequestError;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::FsCreateDirectoryParams;
use codex_app_server_protocol::FsCreateDirectoryResponse;
use codex_app_server_protocol::FsGetMetadataParams;
use codex_app_server_protocol::FsGetMetadataResponse;
use codex_app_server_protocol::FsReadFileParams;
use codex_app_server_protocol::FsReadFileResponse;
use codex_app_server_protocol::FsRemoveParams;
use codex_app_server_protocol::FsRemoveResponse;
use codex_app_server_protocol::FsWriteFileParams;
use codex_app_server_protocol::FsWriteFileResponse;
use codex_app_server_protocol::JSONRPCRequest;
use codex_app_server_protocol::RequestId;
use codex_protocol::ThreadId;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::LegacyAppPathString;
use codex_utils_path_uri::PathConvention;
use codex_utils_path_uri::PathUri;
use color_eyre::eyre::Result;
use color_eyre::eyre::WrapErr;
use serde::de::DeserializeOwned;
use serde_json::json;
use tokio::io::AsyncReadExt;
use uuid::Uuid;

mod cloud_preview;
pub(crate) use cloud_preview::ResolvedDocument;

// The socket client accepts 128 MiB messages. Reserve 1 KiB for the JSON-RPC
// envelope, then allow three source bytes per four base64 characters.
const MAX_SOCKET_PREVIEW_BYTES: u64 = ((128 << 20) - 1024) / 4 * 3;

const MAX_SNAPSHOT_BYTES: u64 = 8 * 1024 * 1024;

/// A live tab can open files that cannot be read as bounded snapshots.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub(crate) enum ManualOpen {
    #[error("Preview exceeds 8 MiB")]
    TooLarge,
    #[error("Remote file")]
    Remote,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum PreviewUnavailable {
    #[error("Folder previews require a local workspace")]
    RemoteDirectory,
    #[error("Folder changed. Reopen the link.")]
    TargetChanged,
    #[error("Previews busy. Try again.")]
    Busy,
    #[error("Folder exceeds the preview limit")]
    DirectoryTooLarge,
    #[error("Not a UTF-8 text file")]
    InvalidUtf8,
    #[error("Not a text file")]
    Binary,
    #[error("File previews on Windows hosts are unavailable")]
    Windows,
}

impl AppServerFileSystem {
    pub(crate) async fn resolve_thread_file(
        &self,
        source: ThreadId,
        path: &AppServerPath,
    ) -> Result<PathUri> {
        let cwd = self.preview_workspace(source).await?;
        resolve_preview_path(path, &cwd)
    }

    pub(crate) async fn preview_workspace(&self, source: ThreadId) -> Result<PathUri> {
        self.local_preview_workspace(source).await?.ok_or_else(|| {
            color_eyre::eyre::eyre!("File previews require a workspace on the app-server host")
        })
    }

    /// Distinguish a failed thread/read from a workspace that cannot be previewed locally.
    pub(crate) async fn local_preview_workspace(
        &self,
        source: ThreadId,
    ) -> Result<Option<PathUri>, TypedRequestError> {
        // Read only the environment metadata. Other paths in thread/read may be native
        // to a different operating system from the TUI.
        #[derive(serde::Deserialize)]
        struct Workspace {
            environments: Option<Vec<codex_app_server_protocol::ThreadEnvironment>>,
        }
        #[derive(serde::Deserialize)]
        struct Response {
            thread: Workspace,
        }
        let request_id = RequestId::String(Uuid::new_v4().to_string());
        let response: Response = self
            .request_handle
            .request_typed(ClientRequest::ThreadRead {
                request_id,
                params: codex_app_server_protocol::ThreadReadParams {
                    thread_id: source.to_string(),
                    include_turns: false,
                },
            })
            .await?;
        // TODO(anp): Carry the file's environment ID into preview requests to select its workspace.
        let environments = response.thread.environments.as_deref();
        Ok(environments
            .filter(|_| {
                crate::windows_sandbox::host_from_environments(environments)
                    == crate::app::WindowsSandboxHost::Local
            })
            .and_then(|envs| match envs {
                [only] => only.cwd.to_inferred_path_uri(),
                _ => None,
            }))
    }

    pub(crate) async fn checked_preview_workspace(
        &self,
        source: ThreadId,
        original_path: &AppServerPath,
        resolved_path: &PathUri,
    ) -> Result<PathUri> {
        color_eyre::eyre::ensure!(
            resolved_path.infer_path_convention() == Some(PathConvention::Posix),
            PreviewUnavailable::Windows
        );
        let workspace = self.preview_workspace(source).await?;
        color_eyre::eyre::ensure!(
            resolve_preview_path(original_path, &workspace)? == *resolved_path,
            "Workspace changed. Reopen the file to try again."
        );
        Ok(workspace)
    }

    // A size limit or failed decode still leaves a file that Finder can select.
    // Reject stale workspaces and replacements, including a symlink to the original.
    pub(crate) async fn verified_file(
        &self,
        source: ThreadId,
        original: &AppServerPath,
        path: &PathUri,
        file: Option<LocalFile>,
    ) -> Option<LocalFile> {
        let mut file = file?;
        let cwd = self.preview_workspace(source).await.ok()?;
        if !same_document_path(&resolve_preview_path(original, &cwd).ok()?, path) {
            return None;
        }
        if file.viewer == Some(crate::sidebar_file::Viewer::Preview) {
            let image = tokio::fs::canonicalize(path.to_abs_path().ok()?.as_path())
                .await
                .ok()?;
            let root = tokio::fs::canonicalize(cwd.to_abs_path().ok()?.as_path())
                .await
                .ok()?;
            if !path.starts_with(&cwd) || !image.starts_with(root) {
                file.viewer = None;
            }
        }
        file.matches(LocalFile::inspect(path).await?)
            .then_some(file)
    }
}

impl AppServerSession {
    pub(crate) async fn read_preview_file(
        &self,
        source: ThreadId,
        original_path: &AppServerPath,
        resolved_path: &PathUri,
    ) -> Result<Vec<u8>> {
        let fs = self.file_system();
        let workspace = fs
            .checked_preview_workspace(source, original_path, resolved_path)
            .await?;
        // fs/readFile follows symlinks. Only a server-side open can enforce no-follow.
        let path = AppServerPath::from_app_server(resolved_path.inferred_native_path_string());
        if matches!(self.request_handle, AppServerRequestHandle::Remote(_)) {
            self.check_preview_size(&path).await?;
        }
        let bytes = fs.fs_read_file_path(&path).await?;
        color_eyre::eyre::ensure!(
            fs.preview_workspace(source).await? == workspace,
            "Workspace changed. Reopen the file to try again."
        );
        Ok(bytes)
    }

    async fn check_preview_size(&self, path: &AppServerPath) -> Result<()> {
        let metadata = self
            .file_system()
            .request_fs_path::<FsGetMetadataResponse>(
                "fs/getMetadata",
                path,
                |request_id, path| ClientRequest::FsGetMetadata {
                    request_id,
                    params: FsGetMetadataParams { path },
                },
                || json!({ "path": path.as_str() }),
            )
            .await;
        // Older servers may lack the method or omit sizeBytes.
        if let Err(error) = &metadata
            && error
                .downcast_ref::<TypedRequestError>()
                .is_some_and(super::is_method_not_found)
        {
            return Ok(());
        }
        let metadata = metadata?;
        if metadata.is_directory {
            // A local daemon also uses the socket. Its optional folder probe was busy.
            return Err(if self.uses_remote_workspace() {
                PreviewUnavailable::RemoteDirectory
            } else {
                PreviewUnavailable::Busy
            }
            .into());
        }
        if let Some(size) = metadata.size_bytes
            && size > MAX_SOCKET_PREVIEW_BYTES
        {
            let mib = size as f64 / (1 << 20) as f64;
            color_eyre::eyre::bail!("This {mib:.1} MiB file is too large to preview.");
        }
        Ok(())
    }
}

// The file can grow after stat. Read one extra byte to distinguish an exact fit from overflow.
async fn read_snapshot_bytes(reader: impl tokio::io::AsyncRead + Unpin) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader
        .take(MAX_SNAPSHOT_BYTES + 1)
        .read_to_end(&mut bytes)
        .await?;
    color_eyre::eyre::ensure!(
        bytes.len() as u64 <= MAX_SNAPSHOT_BYTES,
        ManualOpen::TooLarge
    );
    Ok(bytes)
}

/// URI equality folds ASCII case for Windows. Two tabs must not share a
/// target when the directory allows case-sensitive names.
pub(crate) fn same_document_path(left: &PathUri, right: &PathUri) -> bool {
    #[cfg(windows)]
    if left.infer_path_convention() == Some(PathConvention::Windows) {
        return matches!(
            (left.to_abs_path(), right.to_abs_path()),
            (Ok(a), Ok(b)) if a.as_path() == b.as_path()
        );
    }
    left == right
}

#[cfg(windows)]
pub(crate) mod windows_preview;

impl AppServerSession {
    pub(crate) fn can_use_local_desktop(&self) -> bool {
        #[cfg(all(test, windows))]
        if self.disable_local_desktop {
            return false;
        }
        !self.uses_remote_workspace()
            && crate::terminal_capabilities::can_use_local_desktop()
            && self.request_handle.platform_os() == Some(std::env::consts::OS)
    }

    pub(crate) async fn read_model_snapshot(
        &self,
        source: ThreadId,
        original_path: &AppServerPath,
        resolved_path: &PathUri,
        local_file: &mut Option<LocalFile>,
    ) -> Result<Vec<u8>> {
        *local_file = None;
        // Never interpret a remote path on the client. fs/readFile cannot bound a read.
        if self.uses_remote_workspace() {
            return Err(ManualOpen::Remote.into());
        }
        let fs = self.file_system();
        let workspace = fs
            .checked_preview_workspace(source, original_path, resolved_path)
            .await?;
        // Like Desktop, local previews use the viewer's access, including symlink targets.
        // Read the opened file directly so even a growing file cannot exceed the snapshot budget.
        let path = resolved_path.to_abs_path()?;
        let mut options = tokio::fs::OpenOptions::new();
        options.read(true);
        // Opening a FIFO must not block before we can check the opened file type.
        #[cfg(unix)]
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY);
        let file = options.open(path.as_path()).await?;
        let metadata = file.metadata().await?;
        color_eyre::eyre::ensure!(metadata.is_file(), "File previews require a regular file");
        #[cfg(not(windows))]
        if self.can_use_local_desktop() {
            *local_file = LocalFile::from_metadata(path.as_path(), &metadata);
        }
        color_eyre::eyre::ensure!(metadata.len() <= MAX_SNAPSHOT_BYTES, ManualOpen::TooLarge);
        let bytes = read_snapshot_bytes(file).await?;
        color_eyre::eyre::ensure!(
            fs.preview_workspace(source).await? == workspace,
            "Workspace changed. Reopen the file to try again."
        );
        Ok(bytes)
    }

    pub(crate) fn supports_local_windows_file_tabs(&self) -> bool {
        cfg!(windows)
            && !self.uses_remote_workspace()
            && self.request_handle.platform_os() == Some("windows")
    }

    pub(crate) fn supports_document_previews(&self) -> bool {
        self.thread_params_mode() != super::ThreadParamsMode::Cloud
            && self.app_server_platform_family() != Some("windows")
            && (self.uses_remote_workspace() || !cfg!(windows))
    }

    pub(crate) fn preview_text(bytes: Vec<u8>) -> Result<String> {
        let text = String::from_utf8(bytes).map_err(|_| PreviewUnavailable::InvalidUtf8)?;
        color_eyre::eyre::ensure!(
            !text
                .chars()
                .any(|ch| ch.is_control() && !matches!(ch, '\t' | '\n' | '\r')),
            PreviewUnavailable::Binary
        );
        Ok(text)
    }

    pub(crate) fn file_system(&self) -> AppServerFileSystem {
        AppServerFileSystem {
            request_handle: self.request_handle(),
        }
    }
}

pub(crate) fn resolve_preview_path(path: &AppServerPath, cwd: &PathUri) -> Result<PathUri> {
    let path = LegacyAppPathString::from_string(
        crate::markdown_render::trim_trailing_local_path_separator(path.as_str()),
    )
    .resolve_against(cwd, /*user_home_dir*/ None)?;
    color_eyre::eyre::ensure!(
        !path.to_url().has_host(),
        "File previews require a path on the app-server host"
    );
    Ok(path)
}

pub(crate) struct AppServerFileSystem {
    pub(crate) request_handle: AppServerRequestHandle,
}

impl AppServerFileSystem {
    pub(crate) async fn fs_create_directory_all_path(&self, path: &AppServerPath) -> Result<()> {
        self.request_fs_path::<FsCreateDirectoryResponse>(
            "fs/createDirectory",
            path,
            |request_id, path| ClientRequest::FsCreateDirectory {
                request_id,
                params: FsCreateDirectoryParams {
                    path,
                    recursive: Some(true),
                },
            },
            || json!({ "path": path.as_str(), "recursive": true }),
        )
        .await
        .map(drop)
    }

    pub(crate) async fn fs_write_file_path(
        &self,
        path: &AppServerPath,
        bytes: Vec<u8>,
    ) -> Result<()> {
        let data_base64 = STANDARD.encode(bytes);
        self.request_fs_path::<FsWriteFileResponse>(
            "fs/writeFile",
            path,
            |request_id, path| ClientRequest::FsWriteFile {
                request_id,
                params: FsWriteFileParams {
                    path,
                    data_base64: data_base64.clone(),
                },
            },
            || json!({ "path": path.as_str(), "dataBase64": data_base64 }),
        )
        .await
        .map(drop)
    }

    pub(crate) async fn fs_read_file_path(&self, path: &AppServerPath) -> Result<Vec<u8>> {
        let response: FsReadFileResponse = self
            .request_fs_path(
                "fs/readFile",
                path,
                |request_id, path| ClientRequest::FsReadFile {
                    request_id,
                    params: FsReadFileParams { path },
                },
                || json!({ "path": path.as_str() }),
            )
            .await?;
        STANDARD
            .decode(response.data_base64)
            .wrap_err("fs/readFile returned invalid base64 data")
    }

    pub(crate) async fn fs_remove_path(&self, path: &AppServerPath) -> Result<()> {
        self.request_fs_path::<FsRemoveResponse>(
            "fs/remove",
            path,
            |request_id, path| ClientRequest::FsRemove {
                request_id,
                params: FsRemoveParams {
                    path,
                    recursive: None,
                    force: None,
                },
            },
            || json!({ "path": path.as_str() }),
        )
        .await
        .map(drop)
    }

    pub(crate) async fn watch_document(&self, path: &AppServerPath, id: Uuid) -> Result<()> {
        // fs/changed notifications use client-native absolute paths. If we can't represent
        // this directory, don't register a watch whose notifications we can't decode.
        let path = AbsolutePathBuf::from_absolute_path_checked(path.as_str())?;
        let _: codex_app_server_protocol::FsWatchResponse = self
            .request_handle
            .request_typed(ClientRequest::FsWatch {
                request_id: RequestId::String(format!("tui-fs-{}", Uuid::new_v4())),
                params: codex_app_server_protocol::FsWatchParams {
                    watch_id: id.to_string(),
                    path,
                },
            })
            .await?;
        Ok(())
    }

    pub(crate) async fn unwatch_document(&self, id: Uuid) {
        let _: Result<codex_app_server_protocol::FsUnwatchResponse, _> = self
            .request_handle
            .request_typed(ClientRequest::FsUnwatch {
                request_id: RequestId::String(format!("tui-fs-{}", Uuid::new_v4())),
                params: codex_app_server_protocol::FsUnwatchParams {
                    watch_id: id.to_string(),
                },
            })
            .await;
    }

    async fn request_fs_path<T: DeserializeOwned>(
        &self,
        method: &str,
        path: &AppServerPath,
        local_request: impl FnOnce(RequestId, AbsolutePathBuf) -> ClientRequest,
        remote_params: impl FnOnce() -> serde_json::Value,
    ) -> Result<T> {
        let request_id = RequestId::String(format!("tui-fs-{}", Uuid::new_v4()));
        match &self.request_handle {
            AppServerRequestHandle::Cloud(_) => Err(color_eyre::eyre::eyre!(
                "{method} is unavailable for this backend"
            )),
            AppServerRequestHandle::Remote(handle) => {
                let response = handle
                    .request_json_rpc(JSONRPCRequest {
                        id: request_id,
                        method: method.to_string(),
                        params: Some(remote_params()),
                        trace: None,
                    })
                    .await
                    .wrap_err_with(|| format!("{method} failed in TUI"))?;
                serde_json::from_value(response.map_err(|mut source| {
                    // Callers log these errors. Keep raw server diagnostics out of the logs.
                    source.data = None;
                    TypedRequestError::Server {
                        method: method.to_string(),
                        source,
                    }
                })?)
                .wrap_err_with(|| format!("{method} returned invalid data"))
            }
            AppServerRequestHandle::InProcess(_) => {
                let path = AbsolutePathBuf::from_absolute_path_checked(path.as_str())
                    .wrap_err_with(|| format!("invalid local app-server fs path {path}"))?;
                self.request_handle
                    .request_typed(local_request(request_id, path))
                    .await
                    .wrap_err_with(|| format!("{method} failed in TUI"))
            }
        }
    }
}

#[cfg(test)]
#[path = "fs_preview_tests.rs"]
mod preview_tests;
