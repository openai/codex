//! Resolve executor-local state and launch the decoded MXC helper request.

use std::collections::HashMap;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::path::PathBuf;
use std::time::Instant;

use anyhow::Result;
use anyhow::ensure;
use codex_utils_path_uri::PathUri;
use windows_sys::Win32::Foundation::RPC_E_CHANGED_MODE;
use windows_sys::Win32::Globalization::CSTR_EQUAL;
use windows_sys::Win32::Globalization::CompareStringOrdinal;
use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS;
use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
use windows_sys::Win32::Storage::FileSystem::GetFinalPathNameByHandleW;
use windows_sys::Win32::Storage::FileSystem::GetLogicalDrives;
use windows_sys::Win32::Storage::FileSystem::VOLUME_NAME_NT;
use windows_sys::Win32::System::Com::COINIT_MULTITHREADED;
use windows_sys::Win32::System::Com::CoInitializeEx;
use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::System::Com::CoUninitialize;
use windows_sys::Win32::System::SystemInformation::GetWindowsDirectoryW;
use windows_sys::Win32::System::WindowsProgramming::DRIVE_REMOTE;
use windows_sys::Win32::UI::Shell::FOLDERID_ProgramData;
use windows_sys::Win32::UI::Shell::FOLDERID_ProgramFiles;
use windows_sys::Win32::UI::Shell::FOLDERID_ProgramFilesX86;
use windows_sys::Win32::UI::Shell::SHGetKnownFolderPath;

struct ComUninitializeGuard;

impl Drop for ComUninitializeGuard {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

pub(super) fn log_launch(event: impl std::fmt::Display) {
    let pid = std::process::id();
    codex_windows_sandbox::log_runtime_note(&format!("MXC pid={pid} {event}"));
}

pub(super) fn prepare() -> Result<mxc_sdk::v1::ContainerRequest> {
    if let Some(codex_home) = std::env::args_os().nth(2) {
        codex_windows_sandbox::init_runtime_log(Path::new(&codex_home));
    }
    log_launch("phase=prepare_request");
    let preparing = Instant::now();
    ensure!(
        crate::is_available(),
        "native MXC is unavailable on this Windows build"
    );
    // Read the already-filtered wrapper environment, rejecting lossy values
    // instead of inheriting a different environment inside the sandbox.
    let mut env = std::env::vars_os()
        .map(|(key, value)| {
            let key = key
                .into_string()
                .map_err(|_| anyhow::anyhow!("MXC requires Unicode environment variable names"))?;
            let value = value
                .into_string()
                .map_err(|_| anyhow::anyhow!("MXC requires Unicode environment variable values"))?;
            Ok((key, value))
        })
        .collect::<Result<HashMap<_, _>>>()?;
    // Serde errors can quote arbitrary payload values; do not print them to stderr.
    let command = crate::transport::decode(&mut env)
        .map_err(|_| anyhow::anyhow!("invalid MXC launcher request"))?;
    let kind = match command.command.as_slice() {
        [_, arg] if arg == "--codex-run-as-fs-helper" => "fs_helper",
        _ => "command",
    };
    log_launch(format_args!("phase=prepare_volumes kind={kind}"));
    let command_cwd = std::env::current_dir()?;
    let volumes = volume_roots(&command.sandbox_policy_cwd, &command_cwd)?;
    let volume_count = volumes.len();
    log_launch(format_args!(
        "phase=prepare_known_folders volumes={volume_count}"
    ));
    let platform_roots = platform_read_roots()?;
    // The transport itself proves this is an explicit child environment; it
    // may intentionally contain no variables once launcher state is removed.
    let request = crate::policy::build_request(
        &command,
        &command_cwd,
        env.into_iter()
            .map(|(key, value)| format!("{key}={value}"))
            .collect(),
        &volumes,
        &platform_roots,
    )?;
    let prep_ms = preparing.elapsed().as_millis();
    log_launch(format_args!("phase=spawn prep_ms={prep_ms}"));
    Ok(request)
}

pub(super) fn volume_roots(
    policy_cwd: &std::path::Path,
    command_cwd: &std::path::Path,
) -> Result<Vec<PathBuf>> {
    let mask = unsafe { GetLogicalDrives() };
    ensure!(
        mask != 0,
        "cannot enumerate Windows volumes: {}",
        std::io::Error::last_os_error()
    );
    let mut volumes: Vec<PathBuf> = (0..26)
        .filter(|index| mask & (1 << index) != 0)
        .map(|index| PathBuf::from(format!("{}:\\", (b'A' + index as u8) as char)))
        .collect();
    // An explicit UNC cwd has no drive letter and is absent from GetLogicalDrives.
    for cwd in [policy_cwd, command_cwd] {
        if let Some(root) = cwd.ancestors().last() {
            volumes.push(root.to_path_buf());
        }
    }
    Ok(volumes)
}

// Default reads cover local volumes and cwd shares, not unrelated network shares.
// Explicit grants follow the normal policy path.
pub(super) fn implicit_read_roots(
    volume_roots: &[PathBuf],
    policy_cwd: &Path,
    command_cwd: &Path,
) -> std::io::Result<Vec<PathUri>> {
    volume_roots
        .iter()
        .filter(|root| {
            let wide = root
                .as_os_str()
                .encode_wide()
                .chain([0])
                .collect::<Vec<_>>();
            let drive_type = unsafe { GetDriveTypeW(wide.as_ptr()) };
            drive_type != DRIVE_REMOTE
                || policy_cwd.starts_with(root)
                || command_cwd.starts_with(root)
        })
        .map(PathUri::from_host_native_path)
        .collect()
}

// SMB need not support FileIdInfo. Query the resolved NT names through handles
// opened with zero requested access, including on directories denying metadata reads.
pub(super) fn same_final_directory(left: &Path, right: &Path) -> io::Result<bool> {
    let left = final_nt_path(left)?;
    let right = final_nt_path(right)?;
    // Both buffers contain exactly the wide name returned by the kernel.
    let comparison = unsafe {
        CompareStringOrdinal(
            left.as_ptr(),
            left.len() as i32,
            right.as_ptr(),
            right.len() as i32,
            /*bignorecase*/ 1,
        )
    };
    if comparison == 0 {
        return Err(io::Error::last_os_error());
    }
    if comparison == CSTR_EQUAL {
        return Ok(true);
    }
    // A share can export a local volume or the same directory as another
    // share. Different redirector names do not establish distinct objects.
    let local_disk = |name: &[u16]| {
        String::from_utf16_lossy(name)
            .strip_prefix(r"\Device\HarddiskVolume")
            .and_then(|suffix| suffix.split('\\').next())
            .is_some_and(|number| !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()))
    };
    if local_disk(&left) && local_disk(&right) {
        return Ok(false);
    }
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "directory identities are unavailable across these NT namespaces",
    ))
}

fn final_nt_path(path: &Path) -> io::Result<Vec<u16>> {
    let directory = std::fs::OpenOptions::new()
        .access_mode(0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    let mut name = vec![0; 260];
    loop {
        // The handle stays open and name is writable for the supplied length.
        let length = unsafe {
            GetFinalPathNameByHandleW(
                directory.as_raw_handle(),
                name.as_mut_ptr(),
                name.len() as u32,
                VOLUME_NAME_NT,
            )
        } as usize;
        if length == 0 {
            return Err(io::Error::last_os_error());
        }
        if length < name.len() {
            name.truncate(length);
            return Ok(name);
        }
        name.resize(length + 1, 0);
    }
}

fn platform_read_roots() -> Result<Vec<PathBuf>> {
    use std::os::windows::ffi::OsStringExt;

    let mut buffer = vec![0u16; 32768];
    let length = unsafe { GetWindowsDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) };
    ensure!(
        length > 0 && (length as usize) < buffer.len(),
        "cannot locate the Windows directory"
    );
    let com_status = unsafe { CoInitializeEx(std::ptr::null(), COINIT_MULTITHREADED as u32) };
    ensure!(
        com_status >= 0 || com_status == RPC_E_CHANGED_MODE,
        "cannot initialize COM: HRESULT {com_status:#010x}"
    );
    let _com = (com_status >= 0).then(|| ComUninitializeGuard);
    let mut roots = vec![PathBuf::from(std::ffi::OsString::from_wide(
        &buffer[..length as usize],
    ))];
    for folder in [
        FOLDERID_ProgramFiles,
        FOLDERID_ProgramFilesX86,
        FOLDERID_ProgramData,
    ] {
        let mut path = std::ptr::null_mut();
        let status = unsafe {
            SHGetKnownFolderPath(&folder, /*dwflags*/ 0, std::ptr::null_mut(), &mut path)
        };
        if status >= 0 && !path.is_null() {
            let mut length = 0;
            unsafe {
                while *path.add(length) != 0 {
                    length += 1;
                }
                roots.push(PathBuf::from(std::ffi::OsString::from_wide(
                    std::slice::from_raw_parts(path, length),
                )));
                CoTaskMemFree(path.cast());
            }
        } else {
            if !path.is_null() {
                unsafe { CoTaskMemFree(path.cast()) };
            }
            anyhow::bail!(
                "cannot locate required Windows platform directory: HRESULT {status:#010x}"
            );
        }
    }
    Ok(roots)
}
