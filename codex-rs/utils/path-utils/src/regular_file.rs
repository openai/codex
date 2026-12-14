//! Regular file opens for ordinary I/O and reads that reject a final symlink.

use std::fs::File;
use std::fs::OpenOptions;
use std::io;
use std::path::Path;

#[derive(Clone, Copy)]
pub enum RegularFileMode {
    Read,
    /// Only the final path component is protected against symlink traversal.
    ReadNoFollow,
    /// Create or truncate the file, following symlinks.
    Replace,
}

/// Open without waiting for a Unix FIFO writer or allowing Windows pipe impersonation.
pub fn open_regular_file(path: &Path, mode: RegularFileMode) -> io::Result<File> {
    open_regular_file_with_validation(path, mode, validate_regular_file)
}

fn open_regular_file_with_validation(
    path: &Path,
    mode: RegularFileMode,
    validate: impl FnOnce(&File, &Path) -> io::Result<()>,
) -> io::Result<File> {
    let mut options = OpenOptions::new();
    match mode {
        RegularFileMode::Read | RegularFileMode::ReadNoFollow => {
            options.read(true);
        }
        RegularFileMode::Replace => {
            options.write(true).create(true).truncate(false);
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let flags = match mode {
            RegularFileMode::ReadNoFollow => libc::O_NONBLOCK | libc::O_NOFOLLOW,
            RegularFileMode::Read | RegularFileMode::Replace => libc::O_NONBLOCK,
        };
        options.custom_flags(flags);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        use windows_sys::Win32::Storage::FileSystem::SECURITY_IDENTIFICATION;
        options.security_qos_flags(SECURITY_IDENTIFICATION);
        if matches!(mode, RegularFileMode::ReadNoFollow) {
            options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        }
    }
    let file = options.open(path)?;
    validate(&file, path)?;
    // Metadata access can be denied even when opening the file for writing succeeds.
    if matches!(mode, RegularFileMode::Replace) {
        file.set_len(/*size*/ 0)?;
    }
    Ok(file)
}

/// Validate the opened handle so a path change cannot redirect the check.
pub fn validate_regular_file(file: &File, path: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::FILE_TYPE_DISK;
        use windows_sys::Win32::Storage::FileSystem::GetFileType;

        // SAFETY: file owns this handle for the duration of the call.
        if unsafe { GetFileType(file.as_raw_handle()) } != FILE_TYPE_DISK {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("path `{}` is not a disk file", path.display()),
            ));
        }
    }
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("path `{}` is not a file", path.display()),
        ));
    }
    Ok(())
}

#[cfg(test)]
#[path = "regular_file_tests.rs"]
mod tests;
