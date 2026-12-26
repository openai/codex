//! Windows file tabs validate the path locally and read content through the app-server.
//! Keep sidebar actions pinned to system viewers. Transcript links can also open
//! documents through the user's registered browser or file association.

use super::Action;
use super::Identity;
use super::LocalFile;
use super::SAFE_WORKSPACE_EXTENSIONS;
use super::Viewer;
use cap_fs_ext::MetadataExt as _;
use codex_utils_path_uri::PathUri;
use codex_windows_sandbox::DirectoryOpenDisposition;
use codex_windows_sandbox::open_directory_no_reparse;
use std::ffi::OsString;
use std::fs::File;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::fs::MetadataExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::path::Prefix;
use windows_sys::Win32::Storage::FileSystem::BY_HANDLE_FILE_INFORMATION;
use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
use windows_sys::Win32::Storage::FileSystem::FILE_LIST_DIRECTORY;
use windows_sys::Win32::Storage::FileSystem::FILE_READ_ATTRIBUTES;
use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
use windows_sys::Win32::Storage::FileSystem::FILE_TRAVERSE;
use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
use windows_sys::Win32::Storage::FileSystem::GetFileInformationByHandle;
use windows_sys::Win32::System::Com;
use windows_sys::Win32::System::Threading::WaitForInputIdle;
use windows_sys::Win32::UI::Shell;
use windows_sys::Win32::UI::Shell::CSIDL_WINDOWS;
use windows_sys::Win32::UI::Shell::SHGetFolderPathW;
use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

fn checked_path(path: &Path) -> Option<&Path> {
    let path = dunce::simplified(path);
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return None;
    };
    let Prefix::Disk(drive) = prefix.kind() else {
        return None;
    };
    let root = [u16::from(drive), u16::from(b':'), u16::from(b'\\'), 0];
    const DRIVE_FIXED: u32 = 3;
    // SAFETY: root is a NUL-terminated drive root.
    if !path.is_absolute() || unsafe { GetDriveTypeW(root.as_ptr()) } != DRIVE_FIXED {
        return None;
    }
    // Reject alternate streams, ambiguous path components and reparse points
    // before descending into each child.
    let mut current = PathBuf::new();
    for part in path.components() {
        current.push(part);
        if let Component::Normal(name) = part {
            let name = name.to_str()?;
            if name.contains([':', '"'])
                || name.ends_with([' ', '.'])
                || name.chars().any(char::is_control)
                || current.symlink_metadata().ok()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT
                    != 0
            {
                return None;
            }
        }
    }
    Some(path)
}

fn inspect(path: &Path) -> Option<(LocalFile, File)> {
    let path = checked_path(path)?;
    let file = File::options()
        // Metadata-only access doesn't participate in Windows share checks.
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return None;
    }
    let mut info = std::mem::MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
    // SAFETY: the file owns a live handle and success initializes the entire output.
    let info = unsafe {
        if GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) == 0 {
            return None;
        }
        info.assume_init()
    };
    let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    if index == 0 {
        return None;
    }
    let viewer = path
        .extension()
        .and_then(|ext| ext.to_str())
        .filter(|_| metadata.len() <= 8 << 20)
        .and_then(|ext| match ext.to_ascii_lowercase().as_str() {
            "html" | "htm" => Some(Viewer::SidebarOnly),
            ext if SAFE_WORKSPACE_EXTENSIONS.contains(&ext) => Some(Viewer::Default),
            _ => None,
        });
    Some((
        LocalFile {
            identity: Identity::File(
                info.dwVolumeSerialNumber,
                index,
                metadata.last_write_time(),
                metadata.file_size(),
            ),
            viewer,
        },
        file,
    ))
}

impl LocalFile {
    pub(crate) async fn inspect(path: &PathUri) -> Option<Self> {
        let path = path.to_abs_path().ok()?;
        tokio::task::spawn_blocking(move || inspect(path.as_path()).map(|(file, _)| file))
            .await
            .ok()?
    }

    pub(crate) fn size_bytes(self) -> u64 {
        match self.identity {
            Identity::File(_, _, _, size) => size,
            Identity::Folder(_) => 0,
        }
    }

    /// HTML can be read as source without granting the Notepad action.
    pub(crate) async fn pin_text_preview(self, path: &PathUri) -> Option<Vec<File>> {
        if !matches!(self.viewer, Some(Viewer::Default | Viewer::SidebarOnly)) {
            return None;
        }
        let path = path.to_abs_path().ok()?;
        tokio::task::spawn_blocking(move || self.pin_path(dunce::simplified(path.as_path())))
            .await
            .ok()?
    }

    // Keep the path stable through the preview read or desktop handoff.
    fn pin_parents(path: &Path) -> Option<Vec<File>> {
        let mut handles = Vec::new();
        let parents = path.ancestors().skip(1).collect::<Vec<_>>();
        for parent in parents.into_iter().rev() {
            let dir = open_directory_no_reparse(
                parent,
                FILE_TRAVERSE,
                FILE_SHARE_READ,
                DirectoryOpenDisposition::OpenExisting,
            )
            .ok()?;
            handles.push(File::from(dir));
        }
        Some(handles)
    }

    // Commas are valid in a local path but can separate arguments in Explorer.
    pub(crate) fn supports_explorer(path: &PathUri) -> bool {
        !path.inferred_native_path_string().contains(',')
    }

    pub(crate) fn is_directory(path: &Path) -> bool {
        checked_path(path).is_some_and(|path| path.symlink_metadata().is_ok_and(|m| m.is_dir()))
    }

    pub(crate) fn pin_directory(path: &Path) -> Option<(cap_std::fs::Dir, Vec<File>)> {
        let path = checked_path(path)?;
        let parents = Self::pin_parents(path)?;
        let handle = open_directory_no_reparse(
            path,
            FILE_TRAVERSE | FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ,
            DirectoryOpenDisposition::OpenExisting,
        )
        .ok()?;
        Some((cap_std::fs::Dir::from_std_file(File::from(handle)), parents))
    }

    pub(crate) fn pin_path(self, path: &Path) -> Option<Vec<File>> {
        if let Identity::Folder(expected) = self.identity {
            let (dir, mut handles) = Self::pin_directory(path)?;
            let meta = dir.dir_metadata().ok()?;
            if (meta.dev(), meta.ino()) != expected {
                return None;
            }
            handles.push(dir.into_std_file());
            return Some(handles);
        }
        let mut handles = Self::pin_parents(path)?;
        let (observed, file) = inspect(path)?;
        if observed != self {
            return None;
        }
        handles.push(file);
        Some(handles)
    }

    pub(crate) fn perform(
        self,
        action: Action,
        path: &PathUri,
        canceled: impl Fn() -> bool,
    ) -> Result<(), &'static str> {
        const CHANGED: &str = "File changed. Reopen preview.";
        const FAILED: &str = "Could not open file";
        if (action == Action::Reveal && !Self::supports_explorer(path))
            || (action != Action::Reveal && self.is_folder())
        {
            return Err(FAILED);
        }
        let path = path.to_abs_path().map_err(|_| CHANGED)?;
        let path = dunce::simplified(path.as_path());
        let mut buffer = [0u16; 260];
        // SAFETY: SHGetFolderPathW takes a writable MAX_PATH buffer for this user.
        let status = unsafe {
            SHGetFolderPathW(
                std::ptr::null_mut(),
                CSIDL_WINDOWS as i32,
                std::ptr::null_mut(),
                0,
                buffer.as_mut_ptr(),
            )
        };
        let end = buffer.iter().position(|unit| *unit == 0).ok_or(FAILED)?;
        let windows = PathBuf::from(OsString::from_wide(&buffer[..end]));
        if status != 0 || !windows.is_absolute() {
            return Err(FAILED);
        }
        // Hold the checked path through GUI startup. A running instance may
        // receive the path later, after the OS handoff.
        let _handles = self.pin_path(path).ok_or(CHANGED)?;
        if canceled() {
            return Err(CHANGED);
        }
        let mut command = match action {
            Action::Reveal => {
                let mut command =
                    codex_utils_process::background_command(windows.join("explorer.exe"));
                if !self.is_folder() {
                    command.arg("/select,");
                }
                command
            }
            Action::Open if self.viewer == Some(Viewer::Default) => {
                codex_utils_process::background_command(windows.join("System32/notepad.exe"))
            }
            Action::Open => return Err(FAILED),
            Action::OpenBrowser | Action::OpenDefault => {
                if action == Action::OpenBrowser {
                    // Use the registered browser even if an editor owns .html.
                    let url = url::Url::from_file_path(path).map_err(|_| FAILED)?;
                    return webbrowser::open(url.as_str()).map_err(|_| FAILED);
                }
                // Bind the open verb to the document type selected by the link
                // policy. Keep the working directory outside the workspace.
                let ext = path
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .ok_or(FAILED)?;
                let class: Vec<_> = format!(".{ext}").encode_utf16().chain([0]).collect();
                let file: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
                let mut info = Shell::SHELLEXECUTEINFOW {
                    cbSize: size_of::<Shell::SHELLEXECUTEINFOW>() as u32,
                    fMask: Shell::SEE_MASK_CLASSNAME
                        | Shell::SEE_MASK_NOASYNC
                        | Shell::SEE_MASK_FLAG_NO_UI,
                    lpClass: class.as_ptr(),
                    lpFile: file.as_ptr(),
                    lpDirectory: buffer.as_ptr(),
                    lpVerb: windows_sys::w!("open"),
                    nShow: SW_SHOWNORMAL,
                    ..Default::default()
                };
                // SAFETY: All strings are NUL-terminated and live through the
                // synchronous handoff. Balance COM initialization on this worker.
                let opened = unsafe {
                    if Com::CoInitializeEx(
                        std::ptr::null(),
                        (Com::COINIT_APARTMENTTHREADED | Com::COINIT_DISABLE_OLE1DDE) as u32,
                    ) < 0
                    {
                        return Err(FAILED);
                    }
                    let opened = Shell::ShellExecuteExW(&mut info);
                    Com::CoUninitialize();
                    opened
                };
                return (opened != 0).then_some(()).ok_or(FAILED);
            }
        };
        let child = command
            .current_dir(windows)
            .arg(path)
            .spawn()
            .map_err(|_| FAILED)?;
        // SAFETY: child owns the handle. Bound the wait even for a stalled GUI.
        unsafe {
            WaitForInputIdle(child.as_raw_handle(), /*dwmilliseconds*/ 5_000)
        };
        Ok(())
    }
}

#[cfg(test)]
#[path = "windows_tests.rs"]
mod tests;
