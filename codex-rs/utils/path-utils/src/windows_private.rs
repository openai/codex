//! Creates and opens Windows files and directories private to the current user.

use std::fs::File;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsHandle;
use std::os::windows::io::AsRawHandle;
use std::os::windows::io::BorrowedHandle;
use std::os::windows::io::FromRawHandle;
use std::os::windows::io::OwnedHandle;
use std::path::Path;
use std::path::PathBuf;
use std::ptr;

use windows_sys::Win32::Foundation::GENERIC_READ;
use windows_sys::Win32::Foundation::GENERIC_WRITE;
use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::Security::ACCESS_ALLOWED_ACE;
use windows_sys::Win32::Security::ACE_HEADER;
use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows_sys::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
use windows_sys::Win32::Security::Authorization::GetSecurityInfo;
use windows_sys::Win32::Security::Authorization::SE_FILE_OBJECT;
use windows_sys::Win32::Security::CONTAINER_INHERIT_ACE;
use windows_sys::Win32::Security::DACL_SECURITY_INFORMATION;
use windows_sys::Win32::Security::EqualSid;
use windows_sys::Win32::Security::GetAce;
use windows_sys::Win32::Security::GetSecurityDescriptorControl;
use windows_sys::Win32::Security::GetTokenInformation;
use windows_sys::Win32::Security::OBJECT_INHERIT_ACE;
use windows_sys::Win32::Security::OWNER_SECURITY_INFORMATION;
use windows_sys::Win32::Security::SE_DACL_PROTECTED;
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::Security::TOKEN_QUERY;
use windows_sys::Win32::Security::TOKEN_USER;
use windows_sys::Win32::Security::TokenUser;
use windows_sys::Win32::Storage::FileSystem::BY_HANDLE_FILE_INFORMATION;
use windows_sys::Win32::Storage::FileSystem::CREATE_NEW;
use windows_sys::Win32::Storage::FileSystem::CreateDirectoryW;
use windows_sys::Win32::Storage::FileSystem::CreateFileW;
use windows_sys::Win32::Storage::FileSystem::FILE_ALL_ACCESS;
use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY;
use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_NORMAL;
use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS;
use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
use windows_sys::Win32::Storage::FileSystem::FILE_LIST_DIRECTORY;
use windows_sys::Win32::Storage::FileSystem::FILE_READ_ATTRIBUTES;
use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_DELETE;
use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_WRITE;
use windows_sys::Win32::Storage::FileSystem::GetFileInformationByHandle;
use windows_sys::Win32::Storage::FileSystem::READ_CONTROL;
use windows_sys::Win32::System::SystemServices::ACCESS_ALLOWED_ACE_TYPE;
use windows_sys::Win32::System::Threading::GetCurrentProcess;
use windows_sys::Win32::System::Threading::OpenProcessToken;

#[derive(Clone, Copy)]
enum Object {
    Directory,
    File,
    Sidecar,
}

fn private_path(path: &Path) -> io::Result<PathBuf> {
    let absolute = std::path::absolute(path)?;
    let parent = absolute.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let name = absolute.file_name().ok_or(io::ErrorKind::InvalidInput)?;
    // Canonicalize only the parent so the final component can be checked for reparse points.
    Ok(std::fs::canonicalize(parent)?.join(name))
}

fn private_file_path(path: &Path) -> io::Result<PathBuf> {
    // Reject directory syntax before absolute() and file_name() discard the separator.
    if matches!(path.as_os_str().as_encoded_bytes(), [.., b'/' | b'\\']) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    private_path(path)
}

fn with_private_security<T>(
    object: Object,
    create: impl FnOnce(&SECURITY_ATTRIBUTES) -> io::Result<T>,
) -> io::Result<T> {
    let user = current_user()?;
    let user_sid = unsafe { (*(user.as_ptr().cast::<TOKEN_USER>())).User.Sid };
    let mut sid_string = ptr::null_mut();
    if unsafe { ConvertSidToStringSidW(user_sid, &mut sid_string) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut sid_length = 0;
    while unsafe { *sid_string.add(sid_length) } != 0 {
        sid_length += 1;
    }
    let sid =
        String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(sid_string, sid_length) });
    unsafe { LocalFree(sid_string as _) };
    let inheritance = match object {
        Object::Directory => "OICI",
        Object::File | Object::Sidecar => "",
    };
    let sddl: Vec<u16> = format!("O:{sid}D:P(A;{inheritance};FA;;;{sid})")
        .encode_utf16()
        .chain(Some(0))
        .collect();
    let mut descriptor = ptr::null_mut();
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            /*stringsdrevision*/ 1,
            &mut descriptor,
            ptr::null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let result = create(&SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor,
        bInheritHandle: 0,
    });
    unsafe { LocalFree(descriptor as _) };
    result
}

/// Creates or validates a user-only directory. Use the returned path while holding the guard.
pub fn prepare_private_directory(directory: &Path) -> io::Result<(PathBuf, OwnedHandle)> {
    let absolute = std::path::absolute(directory)?;
    std::fs::create_dir_all(absolute.parent().ok_or(io::ErrorKind::InvalidInput)?)?;
    let path = private_path(&absolute)?;
    match open_private_directory(&path) {
        Ok(guarded) => return Ok(guarded),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    with_private_security(Object::Directory, |attributes| {
        if unsafe { CreateDirectoryW(wide.as_ptr(), attributes) } == 0 {
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::AlreadyExists {
                return Err(err);
            }
        }
        Ok(())
    })?;
    open_private_directory(&path)
}

/// Opens a private directory without following its final reparse point or allowing replacement.
pub fn open_private_directory(directory: &Path) -> io::Result<(PathBuf, OwnedHandle)> {
    let path = private_path(directory)?;
    // Listing access makes omission of FILE_SHARE_DELETE pin the path, unlike metadata-only access.
    let file = File::options()
        .access_mode(READ_CONTROL | FILE_READ_ATTRIBUTES | FILE_LIST_DIRECTORY)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(&path)?;
    validate_handle(&file, Object::Directory)?;
    Ok((path, file.into()))
}

/// Creates a new file with a user-only DACL before any bytes can be written.
pub fn create_private_file(path: &Path) -> io::Result<File> {
    let path = private_file_path(path)?;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    with_private_security(Object::File, |attributes| {
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                attributes,
                CREATE_NEW,
                FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
                ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { File::from_raw_handle(handle) })
    })
}

/// Checks the owner and DACL on the file handle that will be used to read its contents.
pub fn open_private_file(path: &Path) -> io::Result<File> {
    open_file(path, Object::File)
}

/// SQLite sidecars can inherit their user-only DACL from the private directory.
/// The caller must hold the private directory guard while using the sidecar.
pub fn check_private_sidecar(path: &Path) -> io::Result<()> {
    open_file(path, Object::Sidecar).map(drop)
}

fn open_file(path: &Path, object: Object) -> io::Result<File> {
    let file = File::options()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(private_file_path(path)?)?;
    validate_handle(&file, object)?;
    Ok(file)
}

fn validate_handle(file: &File, object: Object) -> io::Result<()> {
    let handle = file.as_raw_handle();
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    if unsafe { GetFileInformationByHandle(handle, &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    if (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0)
        != matches!(object, Object::Directory)
        || info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "untrusted private path",
        ));
    }
    let user = current_user()?;
    let user_sid = unsafe { (*(user.as_ptr().cast::<TOKEN_USER>())).User.Sid };
    let mut owner = ptr::null_mut();
    let mut dacl = ptr::null_mut();
    let mut descriptor = ptr::null_mut();
    let status = unsafe {
        GetSecurityInfo(
            handle,
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            ptr::null_mut(),
            &mut dacl,
            ptr::null_mut(),
            &mut descriptor,
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    let trusted = unsafe {
        let mut control = 0;
        let mut revision = 0;
        let mut ace = ptr::null_mut();
        !owner.is_null()
            && EqualSid(owner, user_sid) != 0
            && !dacl.is_null()
            && (*dacl).AceCount == 1
            && GetAce(dacl, /*dwaceindex*/ 0, &mut ace) != 0
            && (*ace.cast::<ACE_HEADER>()).AceType == ACCESS_ALLOWED_ACE_TYPE as u8
            && EqualSid(
                ptr::addr_of_mut!((*ace.cast::<ACCESS_ALLOWED_ACE>()).SidStart).cast(),
                user_sid,
            ) != 0
            && GetSecurityDescriptorControl(descriptor, &mut control, &mut revision) != 0
            && (control & SE_DACL_PROTECTED != 0 || matches!(object, Object::Sidecar))
            && match object {
                Object::File | Object::Sidecar => true,
                Object::Directory => {
                    (*ace.cast::<ACE_HEADER>()).AceFlags
                        == (CONTAINER_INHERIT_ACE | OBJECT_INHERIT_ACE) as u8
                        && (*ace.cast::<ACCESS_ALLOWED_ACE>()).Mask == FILE_ALL_ACCESS
                }
            }
    };
    unsafe { LocalFree(descriptor as _) };
    if !trusted {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "path is not private to the current user",
        ));
    }
    Ok(())
}

// Keep the pointer-aligned buffer alive while using its TOKEN_USER SID.
fn current_user() -> io::Result<Vec<usize>> {
    // Token information contains pointers, so allocate pointer-aligned storage.
    let mut token = ptr::null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    token_user(token.as_handle())
}

/// Returns whether two access tokens belong to the same Windows account.
pub fn tokens_have_same_user(
    left: BorrowedHandle<'_>,
    right: BorrowedHandle<'_>,
) -> io::Result<bool> {
    let left = token_user(left)?;
    let right = token_user(right)?;
    Ok(unsafe {
        EqualSid(
            (*(left.as_ptr().cast::<TOKEN_USER>())).User.Sid,
            (*(right.as_ptr().cast::<TOKEN_USER>())).User.Sid,
        ) != 0
    })
}

fn token_user(token: BorrowedHandle<'_>) -> io::Result<Vec<usize>> {
    let token = token.as_raw_handle();
    let mut length = 0;
    unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            ptr::null_mut(),
            /*tokeninformationlength*/ 0,
            &mut length,
        )
    };
    let mut user = vec![0usize; (length as usize).div_ceil(std::mem::size_of::<usize>())];
    if unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            user.as_mut_ptr().cast(),
            length,
            &mut length,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(user)
}
