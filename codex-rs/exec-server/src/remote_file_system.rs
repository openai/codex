use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use bytes::Bytes;
use codex_file_system::FILE_WRITE_CHUNK_SIZE;
use codex_file_system::metadata_batch_fits;
use codex_protocol::models::ManagedFileSystemPermissions;
use codex_protocol::models::PermissionProfile;
use codex_protocol::permissions::FileSystemPath;
use codex_utils_path_uri::PathUri;
use futures::StreamExt;
use futures::stream::BoxStream;
use tokio::io;
use tokio::sync::OnceCell;
use tokio::sync::OwnedSemaphorePermit;
use tracing::Instrument;
use tracing::instrument::WithSubscriber;
use tracing::trace;
use uuid::Uuid;

use crate::CopyOptions;
use crate::CreateDirectoryOptions;
use crate::ExecServerClient;
use crate::ExecServerError;
use crate::ExecutorFileSystem;
use crate::ExecutorFileSystemFuture;
use crate::FileMetadata;
use crate::FileSystemReadStream;
use crate::FileSystemResult;
use crate::FileSystemSandboxContext;
use crate::GetMetadataOptions;
use crate::ReadDirectoryEntry;
use crate::ReadFileOptions;
use crate::RemoveOptions;
use crate::WalkOptions;
use crate::WalkOutcome;
use crate::WriteFileOptions;
use crate::client::LazyRemoteExecServerClient;
use crate::protocol::FsCanonicalizeParams;
use crate::protocol::FsCloseParams;
use crate::protocol::FsCopyParams;
use crate::protocol::FsCreateDirectoryParams;
use crate::protocol::FsGetMetadataBatchParams;
use crate::protocol::FsGetMetadataParams;
use crate::protocol::FsOpenMode;
use crate::protocol::FsOpenParams;
use crate::protocol::FsReadDirectoryParams;
use crate::protocol::FsReadFileParams;
use crate::protocol::FsRemoveParams;
use crate::protocol::FsWalkParams;
use crate::protocol::FsWriteBlockParams;
use crate::protocol::FsWriteFileParams;

const INVALID_REQUEST_ERROR_CODE: i64 = -32600;
const NOT_FOUND_ERROR_CODE: i64 = -32004;

#[path = "remote_file_stream.rs"]
mod file_stream;

type InFlightMetadataRequest = OnceCell<Result<FileMetadata, Arc<io::Error>>>;

pub(crate) struct RemoteFileSystem {
    client: LazyRemoteExecServerClient,
    // Only the in-flight request map is locked; metadata I/O happens outside this lock.
    metadata_requests: Mutex<HashMap<PathUri, Arc<InFlightMetadataRequest>>>,
}

impl RemoteFileSystem {
    pub(crate) fn new(client: LazyRemoteExecServerClient) -> Self {
        trace!("remote fs new");
        Self {
            client,
            metadata_requests: Mutex::new(HashMap::new()),
        }
    }

    fn lock_metadata_requests(
        &self,
    ) -> MutexGuard<'_, HashMap<PathUri, Arc<InFlightMetadataRequest>>> {
        self.metadata_requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    async fn canonicalize(
        &self,
        path: &PathUri,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<PathUri> {
        trace!("remote fs canonicalize");
        let client = self.client.get().await.map_err(map_remote_error)?;
        let response = client
            .fs_canonicalize(FsCanonicalizeParams {
                path: path.clone(),
                sandbox: read_sandbox(&client, path, sandbox).await?.cloned(),
            })
            .await
            .map_err(map_remote_error)?;
        Ok(response.path)
    }

    async fn read_file(
        &self,
        path: &PathUri,
        options: ReadFileOptions,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<Vec<u8>> {
        trace!("remote fs read_file");
        let client = self.client.get().await.map_err(map_remote_error)?;
        let response = client
            .fs_read_file(FsReadFileParams {
                path: path.clone(),
                follow_symlinks: (!options.follow_symlinks).then_some(false),
                sandbox: read_sandbox(&client, path, sandbox).await?.cloned(),
            })
            .await
            .map_err(map_remote_error)?;
        STANDARD.decode(response.data_base64).map_err(|err| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("remote fs/readFile returned invalid base64 dataBase64: {err}"),
            )
        })
    }

    async fn read_file_stream(
        &self,
        path: &PathUri,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<FileSystemReadStream> {
        trace!("remote fs read_file_stream");
        let client = self.client.get().await.map_err(map_remote_error)?;
        let sandbox = read_sandbox(&client, path, sandbox).await?;
        let registration = FileRegistration::open(client, path, FsOpenMode::Read, sandbox).await?;
        Ok(file_stream::read(registration))
    }

    async fn write_file(
        &self,
        path: &PathUri,
        contents: Vec<u8>,
        options: WriteFileOptions,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<()> {
        trace!("remote fs write_file");
        let client = self.client.get().await.map_err(map_remote_error)?;
        let result = client
            .fs_write_file(FsWriteFileParams {
                path: path.clone(),
                data_base64: STANDARD.encode(contents),
                follow_symlinks: (!options.follow_symlinks).then_some(false),
                sandbox: sandbox.cloned(),
            })
            .await;
        self.lock_metadata_requests().clear();
        result.map_err(map_remote_error)?;
        Ok(())
    }

    async fn create_directory(
        &self,
        path: &PathUri,
        options: CreateDirectoryOptions,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<()> {
        trace!("remote fs create_directory");
        let client = self.client.get().await.map_err(map_remote_error)?;
        let result = client
            .fs_create_directory(FsCreateDirectoryParams {
                path: path.clone(),
                recursive: Some(options.recursive),
                follow_symlinks: (!options.follow_symlinks).then_some(false),
                sandbox: sandbox.cloned(),
            })
            .await;
        self.lock_metadata_requests().clear();
        result.map_err(map_remote_error)?;
        Ok(())
    }

    /// Shares identical unsandboxed metadata requests only while their RPC remains in flight.
    async fn get_metadata(
        &self,
        path: &PathUri,
        options: GetMetadataOptions,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<FileMetadata> {
        if sandbox.is_some() || !options.follow_symlinks {
            return self.get_metadata_uncached(path, options, sandbox).await;
        }

        let request = {
            let mut requests = self.lock_metadata_requests();
            requests.retain(|_, in_flight| Arc::strong_count(in_flight) > 1);
            Arc::clone(requests.entry(path.clone()).or_default())
        };
        let result = match request
            .get_or_init(|| async {
                self.get_metadata_uncached(path, options, /*sandbox*/ None)
                    .await
                    .map_err(Arc::new)
            })
            .await
        {
            Ok(metadata) => Ok(metadata.clone()),
            Err(error) => Err(io::Error::new(error.kind(), error.to_string())),
        };

        let mut requests = self.lock_metadata_requests();
        if requests
            .get(path)
            .is_some_and(|in_flight| Arc::ptr_eq(in_flight, &request))
        {
            requests.remove(path);
        }

        result
    }

    /// Sends a fresh metadata request without sharing another caller's sandbox or result.
    async fn get_metadata_uncached(
        &self,
        path: &PathUri,
        options: GetMetadataOptions,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<FileMetadata> {
        trace!("remote fs get_metadata");
        let client = self.client.get().await.map_err(map_remote_error)?;
        let response = client
            .fs_get_metadata(FsGetMetadataParams {
                path: path.clone(),
                follow_symlinks: (!options.follow_symlinks).then_some(false),
                sandbox: read_sandbox(&client, path, sandbox).await?.cloned(),
            })
            .await
            .map_err(map_remote_error)?;
        Ok(FileMetadata {
            is_directory: response.is_directory,
            is_file: response.is_file,
            is_symlink: response.is_symlink,
            size: response.size,
            created_at_ms: response.created_at_ms,
            modified_at_ms: response.modified_at_ms,
        })
    }

    async fn read_directory(
        &self,
        path: &PathUri,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<Vec<ReadDirectoryEntry>> {
        trace!("remote fs read_directory");
        let client = self.client.get().await.map_err(map_remote_error)?;
        let response = client
            .fs_read_directory(FsReadDirectoryParams {
                path: path.clone(),
                sandbox: read_sandbox(&client, path, sandbox).await?.cloned(),
            })
            .await
            .map_err(map_remote_error)?;
        Ok(response
            .entries
            .into_iter()
            .map(|entry| ReadDirectoryEntry {
                file_name: entry.file_name,
                is_directory: entry.is_directory,
                is_file: entry.is_file,
            })
            .collect())
    }

    async fn walk(
        &self,
        path: &PathUri,
        options: WalkOptions,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<WalkOutcome> {
        trace!("remote fs walk");
        let client = self.client.get().await.map_err(map_remote_error)?;
        client
            .fs_walk(FsWalkParams {
                path: path.clone(),
                options,
                sandbox: read_sandbox(&client, path, sandbox).await?.cloned(),
            })
            .await
            .map_err(map_remote_error)
    }

    async fn remove(
        &self,
        path: &PathUri,
        options: RemoveOptions,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<()> {
        trace!("remote fs remove");
        let client = self.client.get().await.map_err(map_remote_error)?;
        let result = client
            .fs_remove(FsRemoveParams {
                path: path.clone(),
                recursive: Some(options.recursive),
                force: Some(options.force),
                follow_symlinks: (!options.follow_symlinks).then_some(false),
                sandbox: sandbox.cloned(),
            })
            .await;
        self.lock_metadata_requests().clear();
        result.map_err(map_remote_error)?;
        Ok(())
    }

    async fn copy(
        &self,
        source_path: &PathUri,
        destination_path: &PathUri,
        options: CopyOptions,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<()> {
        trace!("remote fs copy");
        let client = self.client.get().await.map_err(map_remote_error)?;
        let result = client
            .fs_copy(FsCopyParams {
                source_path: source_path.clone(),
                destination_path: destination_path.clone(),
                recursive: options.recursive,
                sandbox: sandbox.cloned(),
            })
            .await;
        self.lock_metadata_requests().clear();
        result.map_err(map_remote_error)?;
        Ok(())
    }
}

impl ExecutorFileSystem for RemoteFileSystem {
    fn watch_missing(
        &self,
        missing: Vec<PathUri>,
        present: Option<PathUri>,
    ) -> ExecutorFileSystemFuture<'_, Option<tokio::sync::oneshot::Receiver<()>>> {
        Box::pin(async move {
            self.client
                .get()
                .await
                .map_err(map_remote_error)?
                .fs_watch_missing(missing, present)
                .await
                .map_err(map_remote_error)
        })
    }

    fn write_file_stream<'a>(
        &'a self,
        path: &'a PathUri,
        contents: BoxStream<'a, FileSystemResult<Bytes>>,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, u64> {
        Box::pin(async move {
            let client = self.client.get().await.map_err(map_remote_error)?;
            let _invalidation = MetadataInvalidation(self);
            let mut contents = contents.map(|chunk| {
                let chunk = chunk?;
                if !(1..=FILE_WRITE_CHUNK_SIZE).contains(&chunk.len()) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid file stream block length",
                    ));
                }
                Ok(chunk)
            });
            // Choose the legacy write before opening a stream, so an open or write failure
            // can never cause us to replay a replacement that may have already modified the file.
            if !client
                .supports_file_write_streaming()
                .await
                .map_err(map_remote_error)?
            {
                let mut bytes = Vec::new();
                while let Some(chunk) = contents.next().await {
                    bytes.extend_from_slice(&chunk?);
                }
                let len = bytes.len() as u64;
                self.write_file(path, bytes, WriteFileOptions::default(), sandbox)
                    .await?;
                return Ok(len);
            }

            let registration =
                FileRegistration::open(client, path, FsOpenMode::Replace, sandbox).await?;

            let result: io::Result<u64> = async {
                let mut written = 0_u64;
                while let Some(chunk) = contents.next().await {
                    let chunk = chunk?;
                    let next_offset = written.checked_add(chunk.len() as u64).ok_or_else(|| {
                        io::Error::new(io::ErrorKind::InvalidData, "file stream offset overflow")
                    })?;
                    registration
                        .client
                        .fs_write_block(FsWriteBlockParams {
                            handle_id: registration.handle_id.clone(),
                            offset: written,
                            chunk: chunk.to_vec().into(),
                        })
                        .await
                        .map_err(map_remote_error)?;
                    written = next_offset;
                }
                Ok(written)
            }
            .await;
            let close_result = registration.close().await;
            let written = result?;
            close_result?;
            Ok(written)
        })
    }

    fn canonicalize<'a>(
        &'a self,
        path: &'a PathUri,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, PathUri> {
        Box::pin(RemoteFileSystem::canonicalize(self, path, sandbox))
    }

    fn read_file<'a>(
        &'a self,
        path: &'a PathUri,
        options: ReadFileOptions,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Vec<u8>> {
        Box::pin(RemoteFileSystem::read_file(self, path, options, sandbox))
    }

    fn read_file_stream<'a>(
        &'a self,
        path: &'a PathUri,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, FileSystemReadStream> {
        Box::pin(RemoteFileSystem::read_file_stream(self, path, sandbox))
    }

    fn write_file<'a>(
        &'a self,
        path: &'a PathUri,
        contents: Vec<u8>,
        options: WriteFileOptions,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, ()> {
        Box::pin(RemoteFileSystem::write_file(
            self, path, contents, options, sandbox,
        ))
    }

    fn create_directory<'a>(
        &'a self,
        path: &'a PathUri,
        options: CreateDirectoryOptions,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, ()> {
        Box::pin(RemoteFileSystem::create_directory(
            self, path, options, sandbox,
        ))
    }

    fn get_metadata<'a>(
        &'a self,
        path: &'a PathUri,
        options: GetMetadataOptions,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, FileMetadata> {
        Box::pin(RemoteFileSystem::get_metadata(self, path, options, sandbox))
    }

    fn get_metadata_batch<'a>(
        &'a self,
        paths: &'a [PathUri],
        options: GetMetadataOptions,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Vec<io::Result<FileMetadata>>> {
        Box::pin(async move {
            let Some((first_path, rest)) = paths.split_first() else {
                return Ok(Vec::new());
            };
            let client = self.client.get().await.map_err(map_remote_error)?;
            let convention = first_path.infer_path_convention();
            if !client.supports_metadata_batch()
                || !metadata_batch_fits(paths)
                || rest
                    .iter()
                    .any(|path| path.infer_path_convention() != convention)
            {
                return Err(io::ErrorKind::Unsupported.into());
            }
            let response = client
                .fs_get_metadata_batch(FsGetMetadataBatchParams {
                    paths: paths.to_vec(),
                    follow_symlinks: (!options.follow_symlinks).then_some(false),
                    sandbox: read_sandbox(&client, first_path, sandbox).await?.cloned(),
                })
                .await
                .map_err(map_remote_error)?;
            crate::fs_helper::decode_metadata_batch(response, paths.len())
        })
    }

    fn read_directory<'a>(
        &'a self,
        path: &'a PathUri,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Vec<ReadDirectoryEntry>> {
        Box::pin(RemoteFileSystem::read_directory(self, path, sandbox))
    }

    fn walk<'a>(
        &'a self,
        path: &'a PathUri,
        options: WalkOptions,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, WalkOutcome> {
        Box::pin(RemoteFileSystem::walk(self, path, options, sandbox))
    }

    fn remove<'a>(
        &'a self,
        path: &'a PathUri,
        options: RemoveOptions,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, ()> {
        Box::pin(RemoteFileSystem::remove(self, path, options, sandbox))
    }

    fn copy<'a>(
        &'a self,
        source_path: &'a PathUri,
        destination_path: &'a PathUri,
        options: CopyOptions,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, ()> {
        Box::pin(RemoteFileSystem::copy(
            self,
            source_path,
            destination_path,
            options,
            sandbox,
        ))
    }
}

/// A cancelled write must stop later lookups from joining pre-cancellation metadata requests.
struct MetadataInvalidation<'a>(&'a RemoteFileSystem);

impl Drop for MetadataInvalidation<'_> {
    fn drop(&mut self) {
        self.0.lock_metadata_requests().clear();
    }
}

/// Best-effort remote handle cleanup may outlive a cancelled transfer.
struct FileRegistration {
    client: ExecServerClient,
    handle_id: String,
    unclaimed_slot: Option<OwnedSemaphorePermit>,
    active: bool,
    runtime: tokio::runtime::Handle,
}

impl FileRegistration {
    async fn open(
        client: ExecServerClient,
        path: &PathUri,
        mode: FsOpenMode,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<Self> {
        // Cancellation while waiting must not start an open later, especially a replacement.
        let slot = client
            .acquire_file_open_slot()
            .await
            .map_err(map_remote_error)?;
        let params = FsOpenParams {
            handle_id: Uuid::new_v4().simple().to_string(),
            path: path.clone(),
            mode,
            sandbox: sandbox.cloned(),
        };
        // If the caller disappears, the registration carries the slot through fs/close.
        let open = async move {
            let opened = client.fs_open(params).await.map_err(map_remote_error)?;
            Ok::<_, io::Error>(Self {
                client,
                handle_id: opened.handle_id,
                unclaimed_slot: Some(slot),
                active: true,
                runtime: tokio::runtime::Handle::current(),
            })
        };
        let mut registration = tokio::spawn(open.in_current_span().with_current_subscriber())
            .await
            .map_err(io::Error::other)??;
        // A live stream may need to open another stream before it can make progress.
        registration.unclaimed_slot = None;
        Ok(registration)
    }

    async fn close(mut self) -> FileSystemResult<()> {
        self.client
            .fs_close(FsCloseParams {
                handle_id: self.handle_id.clone(),
            })
            .await
            .map_err(map_remote_error)?;
        self.active = false;
        Ok(())
    }
}

impl Drop for FileRegistration {
    fn drop(&mut self) {
        if self.active {
            let client = self.client.clone();
            let handle_id = std::mem::take(&mut self.handle_id);
            let slot = self.unclaimed_slot.take();
            self.runtime.spawn(async move {
                let _slot = slot;
                let _ = client.fs_close(FsCloseParams { handle_id }).await;
            });
        }
    }
}

// Older executors sandbox any supplied policy. Omit unrestricted read policies only when
// their explicit paths are valid for the read target's convention. The executor rejects foreign
// targets itself; keep uncertain policies intact so it also validates their explicit paths.
async fn read_sandbox<'a>(
    client: &ExecServerClient,
    path: &PathUri,
    sandbox: Option<&'a FileSystemSandboxContext>,
) -> FileSystemResult<Option<&'a FileSystemSandboxContext>> {
    let convention = path.infer_path_convention();
    let sandbox = sandbox.filter(|sandbox| {
        if sandbox.should_read_from_sandbox() {
            return true;
        }
        let PermissionProfile::Managed {
            file_system: ManagedFileSystemPermissions::Restricted { entries, .. },
            ..
        } = &sandbox.permissions
        else {
            return false;
        };
        entries.iter().any(|entry| {
            let FileSystemPath::Path { path } = &entry.path else {
                return false;
            };
            let Some(convention) = convention else {
                return true;
            };
            path.validate_config_path(convention).is_err()
        })
    });
    if sandbox.is_some_and(|sandbox| {
        sandbox.windows_sandbox_selection == crate::WindowsSandboxSelection::Mxc
    }) {
        let info = client.environment_info().await.map_err(map_remote_error)?;
        crate::sandbox_selection::validate_remote_mxc(&info)?;
    }
    Ok(sandbox)
}

pub(crate) fn map_remote_error(error: ExecServerError) -> io::Error {
    match error {
        ExecServerError::Server { code, message } if code == NOT_FOUND_ERROR_CODE => {
            io::Error::new(io::ErrorKind::NotFound, message)
        }
        ExecServerError::Server { code, message } if code == INVALID_REQUEST_ERROR_CODE => {
            io::Error::new(io::ErrorKind::InvalidInput, message)
        }
        ExecServerError::Closed | ExecServerError::Disconnected(_) => {
            io::Error::new(io::ErrorKind::BrokenPipe, "exec-server transport closed")
        }
        error if error.is_retryable_preparation_error() => {
            io::Error::new(io::ErrorKind::BrokenPipe, error.to_string())
        }
        ExecServerError::Server { message, .. } => io::Error::other(message),
        _ => io::Error::other(error.to_string()),
    }
}

#[cfg(all(test, any(unix, windows)))]
#[path = "remote_file_system_path_uri_tests.rs"]
mod path_uri_tests;

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;

    #[test]
    fn transport_errors_map_to_broken_pipe() {
        let errors = [
            ExecServerError::Closed,
            ExecServerError::Disconnected("exec-server transport disconnected".to_string()),
        ];

        let mapped_errors = errors
            .into_iter()
            .map(|error| {
                let error = map_remote_error(error);
                (error.kind(), error.to_string())
            })
            .collect::<Vec<_>>();

        assert_eq!(
            mapped_errors,
            vec![
                (
                    io::ErrorKind::BrokenPipe,
                    "exec-server transport closed".to_string()
                ),
                (
                    io::ErrorKind::BrokenPipe,
                    "exec-server transport closed".to_string()
                ),
            ]
        );
    }

    #[test]
    fn preparation_retryability_controls_filesystem_error_kind() {
        let errors = [
            ExecServerError::ConnectionAttempt(Arc::new(
                ExecServerError::EnvironmentRegistryHttp {
                    status: http::StatusCode::SERVICE_UNAVAILABLE,
                    code: None,
                    message: "registry unavailable".to_string(),
                },
            )),
            ExecServerError::Protocol("exec-server transport closed".to_string()),
        ];

        let kinds = errors
            .into_iter()
            .map(|error| map_remote_error(error).kind())
            .collect::<Vec<_>>();

        assert_eq!(kinds, vec![io::ErrorKind::BrokenPipe, io::ErrorKind::Other]);
    }
}
