//! Read-only validation of Windows daemon rendezvous directories. Pin the
//! validated directory while connecting; never repair an untrusted listener's ACL.

use std::io;
use std::os::windows::io::OwnedHandle;
use std::path::Path;
use std::path::PathBuf;

/// Validates an existing daemon socket directory without creating or changing it.
/// Connect using the returned path and retain the handle through connection setup
/// to prevent replacement of the validated directory. Ancestor junctions are
/// resolved before validation; the socket directory itself must not be a reparse point.
pub fn validate_private_socket_path(socket_path: &Path) -> io::Result<(PathBuf, OwnedHandle)> {
    let absolute = std::path::absolute(socket_path)?;
    let directory = absolute.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let socket_name = absolute.file_name().ok_or(io::ErrorKind::InvalidInput)?;
    let (directory, guard) = codex_utils_path::windows_private::open_private_directory(directory)?;
    Ok((directory.join(socket_name), guard))
}
