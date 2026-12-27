//! Buffered and sandboxed streaming calls to fs/readFile. Capability checks
//! and the request must use the same physical connection.

use std::sync::Arc;
use std::sync::Weak;
use std::sync::atomic::Ordering;

use codex_utils_path_uri::PathUri;

use super::ExecServerClient;
use super::ExecServerError;
use crate::FileSystemReadStream;
use crate::FileSystemSandboxContext;
use crate::protocol::EnvironmentConfigReadParams;
use crate::protocol::FS_READ_FILE_METHOD;
use crate::protocol::FileReadContext;
use crate::protocol::FsReadFileParams;
use crate::protocol::FsReadFileResponse;
use crate::protocol::WireFsReadFileParams;
use crate::rpc::RpcClient;
use crate::rpc::binary_response::BinaryResponse;

/// A descriptor length and a checked stream beginning with the first block.
/// Treat the file as complete only after the stream ends without an error.
pub struct StreamedFile {
    pub size: u64,
    pub stream: FileSystemReadStream,
}

/// A checked read either starts the body or returns inputs for the
/// caller's policy engine. Only the second outcome permits a subsequent open.
pub enum CheckedFileRead {
    Stream(StreamedFile),
    NeedsPolicy(Box<PendingFileRead>),
}

impl CheckedFileRead {
    fn into_stream(self) -> Result<StreamedFile, ExecServerError> {
        match self {
            Self::Stream(file) => Ok(file),
            Self::NeedsPolicy(_) => Err(ExecServerError::Protocol(
                "unexpected file read context".into(),
            )),
        }
    }
}

/// Policy inputs for one open on the physical connection that produced them.
/// Resuming the same logical session does not preserve this authorization.
pub struct PendingFileRead {
    context: FileReadContext,
    client: ExecServerClient,
    checked_by: Weak<RpcClient>,
}

impl PendingFileRead {
    pub fn context(&self) -> &FileReadContext {
        &self.context
    }

    /// Consume the decision without retrying or waiting for recovery.
    pub async fn open(
        self,
        sandbox: &FileSystemSandboxContext,
    ) -> Result<StreamedFile, ExecServerError> {
        let rpc = self.client.rpc_client_without_recovery()?;
        if !self.checked_by.ptr_eq(&Arc::downgrade(&rpc)) {
            return Err(ExecServerError::Disconnected(
                "executor connection changed during file authorization".into(),
            ));
        }
        // Use the exact Arc we compared, even if recovery starts immediately.
        self.client
            .send_file_read(rpc, &self.context.path, Some(sandbox), /*check*/ None)
            .await?
            .into_stream()
    }
}

impl ExecServerClient {
    pub async fn fs_read_file(
        &self,
        params: FsReadFileParams,
    ) -> Result<FsReadFileResponse, ExecServerError> {
        self.call(FS_READ_FILE_METHOD, &WireFsReadFileParams::from(params))
            .await
    }

    /// Starts a single no-follow read. Only absence of the advertised capability
    /// permits a caller to use its legacy path. Never retry a failed open.
    pub async fn fs_read_file_stream(
        &self,
        path: &PathUri,
        sandbox: &FileSystemSandboxContext,
    ) -> Result<Option<StreamedFile>, ExecServerError> {
        self.start_file_read(path, Some(sandbox), /*check*/ None)
            .await?
            .map(CheckedFileRead::into_stream)
            .transpose()
    }

    /// Grant a single-file read only for unchanged paths and empty local layers.
    /// Without a provisional sandbox this only resolves paths and settings.
    /// None means no request was sent on this connection.
    pub async fn fs_read_file_stream_checked(
        &self,
        path: &PathUri,
        check: EnvironmentConfigReadParams,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> Result<Option<CheckedFileRead>, ExecServerError> {
        self.start_file_read(path, sandbox, Some(check)).await
    }

    async fn start_file_read(
        &self,
        path: &PathUri,
        sandbox: Option<&FileSystemSandboxContext>,
        check: Option<EnvironmentConfigReadParams>,
    ) -> Result<Option<CheckedFileRead>, ExecServerError> {
        let rpc = self.rpc_client().await?;
        if !rpc.checked_binary_file_read.load(Ordering::Acquire) {
            return Ok(None);
        }
        self.send_file_read(rpc, path, sandbox, check)
            .await
            .map(Some)
    }

    async fn send_file_read(
        &self,
        rpc: Arc<RpcClient>,
        path: &PathUri,
        sandbox: Option<&FileSystemSandboxContext>,
        check: Option<EnvironmentConfigReadParams>,
    ) -> Result<CheckedFileRead, ExecServerError> {
        let mut params = WireFsReadFileParams::from(FsReadFileParams {
            path: path.clone(),
            follow_symlinks: Some(false),
            sandbox: sandbox.cloned(),
        });
        params.stream_response = true;
        params.check_config = check;
        // Replacement invalidates even a complete reply queued by the old
        // reader. Ordinary transport EOF leaves that reply usable.
        let reply = Arc::clone(&rpc)
            .call_binary(FS_READ_FILE_METHOD, params, self.inner.retired.clone())
            .await?;
        match reply {
            BinaryResponse::Data((size, stream)) if sandbox.is_some() => {
                Ok(CheckedFileRead::Stream(StreamedFile {
                    size,
                    stream: FileSystemReadStream::new(stream),
                }))
            }
            BinaryResponse::Data(_) => {
                Err(ExecServerError::Protocol("unsolicited file body".into()))
            }
            BinaryResponse::Reply(value) => {
                Ok(CheckedFileRead::NeedsPolicy(Box::new(PendingFileRead {
                    context: serde_json::from_value(value)?,
                    client: self.clone(),
                    checked_by: Arc::downgrade(&rpc),
                })))
            }
        }
    }
}
