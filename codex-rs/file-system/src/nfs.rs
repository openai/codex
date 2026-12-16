//! Detects NFS on Linux and macOS without opening the database file.
//! Closing an extra file descriptor could release process-wide POSIX locks on its inode.

use std::io;
use std::path::Path;

/// Returns whether the filesystem containing this path is NFS.
#[cfg(target_os = "linux")]
pub fn is_nfs(path: &Path) -> io::Result<bool> {
    Ok(rustix::fs::statfs(path)?.f_type == rustix::fs::NFS_SUPER_MAGIC)
}

/// Darwin reports the filesystem name in a fixed-size, NUL-terminated field.
#[cfg(target_os = "macos")]
pub fn is_nfs(path: &Path) -> io::Result<bool> {
    let fs_type = rustix::fs::statfs(path)?.f_fstypename;
    Ok(fs_type.map(|byte| byte as u8).starts_with(b"nfs\0"))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn is_nfs(_path: &Path) -> io::Result<bool> {
    Ok(false)
}
