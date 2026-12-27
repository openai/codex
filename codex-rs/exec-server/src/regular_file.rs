use codex_utils_path::RegularFileMode;
use codex_utils_path::open_regular_file;
use std::io;
use std::path::Path;
use tokio::io::AsyncReadExt;

use crate::fs_helper::FsHelperOpenMode;

#[cfg(windows)]
pub(crate) fn is_file_lock_error(error: &io::Error) -> bool {
    use windows_sys::Win32::Foundation::ERROR_LOCK_VIOLATION;
    use windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION;

    error.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32)
        || error.raw_os_error() == Some(ERROR_LOCK_VIOLATION as i32)
}

#[cfg(not(windows))]
pub(crate) fn is_file_lock_error(_: &io::Error) -> bool {
    false
}

pub(crate) async fn open(path: &Path, mode: FsHelperOpenMode) -> io::Result<tokio::fs::File> {
    let mode = match mode {
        FsHelperOpenMode::Read => RegularFileMode::Read,
        FsHelperOpenMode::ReadNoFollow => {
            // Avoid opening known Unix devices. Windows metadata would open a
            // second handle. Both platforms validate the actual read handle.
            #[cfg(unix)]
            if !crate::no_follow::metadata(path).await?.is_file {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "not a regular file",
                ));
            }
            let path = path.to_owned();
            return tokio::task::spawn_blocking(move || {
                crate::no_follow::open_file(&path).map(tokio::fs::File::from_std)
            })
            .await
            .map_err(io::Error::other)?;
        }
        FsHelperOpenMode::Replace => RegularFileMode::Replace,
    };
    open_with_mode(path, mode).await
}

async fn open_with_mode(path: &Path, mode: RegularFileMode) -> io::Result<tokio::fs::File> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        open_regular_file(&path, mode).map(tokio::fs::File::from_std)
    })
    .await
    .map_err(|error| io::Error::other(format!("filesystem task failed: {error}")))?
}

/// Reads a regular UTF-8 file without following a symlink at its final path component.
pub async fn read_sensitive_file_to_string(path: &Path) -> io::Result<String> {
    let mut file = open_with_mode(path, RegularFileMode::ReadNoFollow).await?;
    let mut contents = String::new();
    file.read_to_string(&mut contents).await?;
    Ok(contents)
}

#[cfg(test)]
#[path = "regular_file_tests.rs"]
mod tests;
