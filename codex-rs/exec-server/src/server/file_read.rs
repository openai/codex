//! Filesystem I/O for a negotiated streaming read. Opening, sizing and reading
//! always refer to the same sandboxed descriptor.

use std::io;
use std::sync::Arc;

use codex_exec_server_protocol::JSONRPCErrorError;
use codex_utils_path_uri::PathUri;
use tokio::io::AsyncReadExt;
use tokio::sync::Semaphore;

use super::ExecServerHandler;
use crate::fs_helper::FsHelperOpenMode;
use crate::protocol::EnvironmentConfigReadParams;
use crate::protocol::FileReadContext;
use crate::protocol::FsCanonicalizeParams;
use crate::protocol::FsReadFileParams;
use crate::rpc::binary_response::MAX_STREAMS;
use crate::rpc::binary_response::ResponseStream;
use crate::rpc::binary_response::wait_for_capacity;
use crate::rpc::internal_error;
use crate::rpc::invalid_params;

#[derive(Clone)]
pub(in crate::server) struct FileReadIo(Arc<Semaphore>);

impl Default for FileReadIo {
    fn default() -> Self {
        Self(Arc::new(Semaphore::new(MAX_STREAMS)))
    }
}

impl FileReadIo {
    // Dropping a Tokio file future does not stop the blocking syscall. The
    // task owns the permit until that one operation finishes, even if its
    // caller disconnects. Only the caller can queue data or read another block.
    async fn run<T: Send + 'static>(
        &self,
        operation: impl Future<Output = Result<T, JSONRPCErrorError>> + Send + 'static,
    ) -> Result<T, JSONRPCErrorError> {
        let permit = wait_for_capacity(Arc::clone(&self.0).acquire_owned())
            .await?
            .map_err(|_| internal_error("download canceled".into()))?;
        tokio::spawn(async move {
            let _permit = permit;
            operation.await
        })
        .await
        .map_err(|_| internal_error("download worker failed".into()))?
    }
}

impl ExecServerHandler {
    pub(in crate::server) async fn stream_file(
        &self,
        stream: Arc<ResponseStream>,
        params: FsReadFileParams,
        check: Option<EnvironmentConfigReadParams>,
    ) -> Result<Option<serde_json::Value>, JSONRPCErrorError> {
        stream
            .run(async {
                if let Some(check) = check
                    && let Some(context) = self.check_read(&params, check).await?
                {
                    return serde_json::to_value(context)
                        .map_err(|_| internal_error("could not encode file read context".into()));
                }
                self.send_file(&stream, params).await?;
                Ok(serde_json::Value::Null)
            })
            .await
    }

    /// The caller approves only the exact names with empty projected settings.
    /// Return fresh policy inputs instead of opening if any assumption changes.
    async fn check_read(
        &self,
        params: &FsReadFileParams,
        mut check: EnvironmentConfigReadParams,
    ) -> Result<Option<FileReadContext>, JSONRPCErrorError> {
        if params.follow_symlinks != Some(false) {
            return Err(invalid_params(
                "checkConfig requires followSymlinks=false".into(),
            ));
        }
        // A failed sibling lookup or cancellation cannot abandon an unbounded
        // number of blocking filesystem operations. Only the caller can open.
        let io = &self.binary_responses()?.file_io;
        let resolve = |path: PathUri| {
            // A blocked syscall must not retain the connection's outbound sender.
            let fs = self.file_system.clone();
            io.run(async move {
                fs.canonicalize(FsCanonicalizeParams {
                    path,
                    sandbox: None,
                })
                .await
            })
        };
        let (file, root) =
            tokio::try_join!(resolve(params.path.clone()), resolve(check.cwd.clone()),)?;
        let requested_root = std::mem::replace(&mut check.cwd, root.path.clone());
        let config = io
            .run(Self::read_local_config(
                check,
                self.runtime_paths.prefer_mxc,
            ))
            .await?;
        if let Some(sandbox) = &params.sandbox
            && file.path == params.path
            && root.path == requested_root
            && root.path == sandbox.cwd
            && file.path != root.path
            && file.path.starts_with(&root.path)
            && config.user_home_dir == sandbox.user_home_dir
            && config.config.layers.is_empty()
            && config.requirements.layers.is_empty()
        {
            return Ok(None);
        }
        Ok(Some(FileReadContext {
            path: file.path,
            root: root.path,
            config,
        }))
    }

    async fn send_file(
        &self,
        stream: &ResponseStream,
        params: FsReadFileParams,
    ) -> Result<(), JSONRPCErrorError> {
        let (Some(false), Some(sandbox)) = (params.follow_symlinks, params.sandbox) else {
            return Err(invalid_params(
                "streaming fs/readFile requires a sandbox and followSymlinks=false".into(),
            ));
        };
        let unavailable = |_: io::Error| invalid_params("file unavailable".into());
        let io = &self.binary_responses()?.file_io;
        let file_system = self.capability_manager.file_system.clone();
        let (file, size) = io
            .run(async move {
                let file = file_system
                    .open_file(&params.path, FsHelperOpenMode::ReadNoFollow, Some(&sandbox))
                    .await
                    .map_err(unavailable)?;
                let size = file.metadata().await.map_err(unavailable)?.len();
                Ok((file, size))
            })
            .await?;
        stream
            .send_body(
                &self.notifications,
                size,
                file,
                |mut file, mut block, last| {
                    io.run(async move {
                        file.read_exact(block.as_mut()).await.map_err(unavailable)?;
                        if last && file.read(&mut [0]).await.map_err(unavailable)? != 0 {
                            return Err(invalid_params("file grew during download".into()));
                        }
                        Ok((file, block))
                    })
                },
            )
            .await
    }
}

#[cfg(test)]
#[path = "file_read_tests.rs"]
mod tests;
