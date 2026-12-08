//! Authenticate the launcher and its local MCP listener before sending data.

#[cfg(not(windows))]
use std::io;
use std::path::PathBuf;

use serde::Deserialize;

use crate::rmcp_client::ByteStream;

#[cfg(windows)]
#[path = "parent_socket_windows.rs"]
mod windows;

/// A socket address supplied by the host process, never by the MCP declaration.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ParentSocket {
    #[cfg_attr(windows, serde(default, deserialize_with = "windows::binding_field"))]
    path: PathBuf,
    #[cfg(not(windows))]
    pid: i32,
    #[cfg(windows)]
    #[serde(flatten)]
    host: windows::HostProcess,
}

impl ParentSocket {
    /// Only the immediate parent may advertise listeners. It may name a different host PID.
    pub fn is_launcher(pid: u32) -> bool {
        #[cfg(unix)]
        let parent = Some(std::os::unix::process::parent_id());
        #[cfg(windows)]
        let parent = windows::parent_pid();
        #[cfg(not(any(unix, windows)))]
        let parent = None;

        parent == Some(pid)
    }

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

    #[cfg(not(any(unix, windows)))]
    pub(crate) async fn connect(&self) -> io::Result<Box<dyn ByteStream>> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
#[path = "parent_socket_tests.rs"]
mod tests;
