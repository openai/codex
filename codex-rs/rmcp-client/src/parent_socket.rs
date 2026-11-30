//! Require a private socket directory and authenticate the MCP listener before sending data.

use std::io;
use std::path::PathBuf;

use serde::Deserialize;

use crate::rmcp_client::ByteStream;

/// A socket address supplied by the host process, never by the MCP declaration.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ParentSocket {
    path: PathBuf,
    pid: i32,
}

impl ParentSocket {
    /// Check the containing directory and the host's identity on every connection.
    #[cfg(unix)]
    pub(crate) async fn connect(&self) -> io::Result<Box<dyn ByteStream>> {
        use std::os::unix::fs::MetadataExt;

        if !self.path.is_absolute() || self.pid <= 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "MCP socket requires an absolute path and positive host PID",
            ));
        }
        // SAFETY: geteuid has no preconditions.
        let uid = unsafe { libc::geteuid() };
        let parent = self.path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let dir = tokio::fs::symlink_metadata(parent).await?;
        if !dir.is_dir() || dir.uid() != uid || dir.mode() & 0o777 != 0o700 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "MCP socket requires a user-owned directory with mode 0700",
            ));
        }
        let stream = tokio::net::UnixStream::connect(&self.path).await?;
        let peer = stream.peer_cred()?;
        if peer.pid() != Some(self.pid) || peer.uid() != uid {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "MCP socket owner differs from launch host",
            ));
        }
        Ok(Box::new(stream))
    }

    #[cfg(not(unix))]
    pub(crate) async fn connect(&self) -> io::Result<Box<dyn ByteStream>> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
#[path = "parent_socket_tests.rs"]
mod tests;
