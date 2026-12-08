//! Accept only a local MCP pipe owned by the advertised process in our logon session.

use std::io;
use std::os::windows::io::AsRawHandle;
use std::os::windows::io::FromRawHandle;
use std::os::windows::io::OwnedHandle;
use std::ptr;
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use serde::Deserializer;
use tokio::net::windows::named_pipe::ClientOptions;
use uuid::Uuid;
use windows_sys::Wdk::System::Threading::NtQueryInformationProcess;
use windows_sys::Wdk::System::Threading::ProcessBasicInformation;
use windows_sys::Win32::Foundation::ERROR_PIPE_BUSY;
use windows_sys::Win32::Foundation::FILETIME;
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::Security::GetTokenInformation;
use windows_sys::Win32::Security::TOKEN_QUERY;
use windows_sys::Win32::Security::TOKEN_STATISTICS;
use windows_sys::Win32::Security::TokenStatistics;
use windows_sys::Win32::Storage::FileSystem::SECURITY_IDENTIFICATION;
use windows_sys::Win32::System::Pipes::GetNamedPipeServerProcessId;
use windows_sys::Win32::System::Threading::GetCurrentProcess;
use windows_sys::Win32::System::Threading::GetProcessTimes;
use windows_sys::Win32::System::Threading::OpenProcess;
use windows_sys::Win32::System::Threading::OpenProcessToken;
use windows_sys::Win32::System::Threading::PROCESS_BASIC_INFORMATION;
use windows_sys::Win32::System::Threading::PROCESS_QUERY_LIMITED_INFORMATION;

use super::ByteStream;
use super::ParentSocket;

/// A decode error drops the entire binding and enables stdio fallback. Keep the
/// binding instead and let the pipe checks reject empty paths, zero PIDs and empty times.
pub(super) fn binding_field<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(T::deserialize(deserializer).unwrap_or_default())
}

#[derive(Deserialize)]
struct HostIdentity {
    #[serde(default, deserialize_with = "binding_field")]
    pid: i32,
    #[serde(default, deserialize_with = "binding_field")]
    creation_time: String,
}

/// Verify the PID hasn't been reused since Desktop published the binding, then
/// keep the handle open to reserve the PID across all subsequent connections.
#[derive(Debug, Clone, Deserialize)]
#[serde(from = "HostIdentity")]
pub(super) struct HostProcess {
    pid: i32,
    handle: Option<Arc<OwnedHandle>>,
}

impl From<HostIdentity> for HostProcess {
    fn from(identity: HostIdentity) -> Self {
        let pid = identity.pid;
        if pid <= 0 {
            return Self { pid, handle: None };
        }
        let expected = identity.creation_time.parse::<u64>().ok();
        // SAFETY: OpenProcess returns a new, non-inheritable handle or NULL.
        let process =
            unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid.cast_unsigned()) };
        let handle = (!process.is_null())
            .then(|| {
                // SAFETY: the non-null handle is owned by this binding.
                unsafe { OwnedHandle::from_raw_handle(process) }
            })
            .filter(|process| {
                creation_time(process.as_raw_handle()).is_ok_and(|ticks| Some(ticks) == expected)
            })
            .map(Arc::new);
        Self { pid, handle }
    }
}

impl PartialEq for HostProcess {
    fn eq(&self, other: &Self) -> bool {
        self.pid == other.pid && self.handle.is_some() == other.handle.is_some()
    }
}

impl Eq for HostProcess {}

/// Windows FILETIME ticks are sent as a decimal string to preserve all 64 bits in JS.
fn creation_time(process: HANDLE) -> io::Result<u64> {
    let mut created = FILETIME::default();
    let mut exited = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: the caller retains the process handle and each output is a writable FILETIME.
    if unsafe { GetProcessTimes(process, &mut created, &mut exited, &mut kernel, &mut user) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
}

/// Ignore inherited endpoints if Windows cannot identify the immediate parent.
pub(super) fn parent_pid() -> Option<u32> {
    let mut info = PROCESS_BASIC_INFORMATION::default();
    // SAFETY: the process pseudo-handle is live, and the output buffer matches the class.
    let status = unsafe {
        NtQueryInformationProcess(
            GetCurrentProcess(),
            ProcessBasicInformation,
            ptr::from_mut(&mut info).cast(),
            size_of::<PROCESS_BASIC_INFORMATION>() as u32,
            ptr::null_mut(),
        )
    };
    if status < 0 || info.InheritedFromUniqueProcessId == 0 {
        return None;
    }
    u32::try_from(info.InheritedFromUniqueProcessId).ok()
}

impl ParentSocket {
    /// Authenticate every new pipe instance before exposing it to the MCP client.
    pub(crate) async fn connect(&self) -> io::Result<Box<dyn ByteStream>> {
        let name = self
            .path
            .to_str()
            .and_then(|path| path.strip_prefix(r"\\.\pipe\codex-mcp-"));
        if self.host.pid <= 0
            || !name.is_some_and(|name| {
                Uuid::try_parse(name).is_ok_and(|id| {
                    id.get_version_num() == 4
                        && id.get_variant() == uuid::Variant::RFC4122
                        && id.to_string() == name
                })
            })
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid local MCP pipe address",
            ));
        }

        let process = self.host.handle.as_ref().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Could not verify MCP launch host",
            )
        })?;
        // A burst of connections can exhaust the listener's pending pipe instances.
        // Only retry busy opens, never a failed identity check.
        let mut options = ClientOptions::new();
        options.security_qos_flags(SECURITY_IDENTIFICATION);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        let pipe = loop {
            match options.open(&self.path) {
                Err(err)
                    if err.raw_os_error() == Some(ERROR_PIPE_BUSY as i32)
                        && tokio::time::Instant::now() < deadline =>
                {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                result => break result?,
            }
        };

        let mut pid = 0;
        // SAFETY: the pipe handle is live, and pid points to a writable DWORD.
        if unsafe { GetNamedPipeServerProcessId(pipe.as_raw_handle(), &mut pid) } == 0 {
            return Err(io::Error::last_os_error());
        }
        if pid != self.host.pid.cast_unsigned() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "MCP pipe owner differs from launch host",
            ));
        }
        // SAFETY: GetCurrentProcess returns a borrowed pseudo-handle.
        if logon_id(process.as_raw_handle())? != logon_id(unsafe { GetCurrentProcess() })? {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "MCP pipe owner is in a different logon session",
            ));
        }
        Ok(Box::new(pipe))
    }
}

/// Compare the token's logon session, which also excludes other logons of the same user.
fn logon_id(process: HANDLE) -> io::Result<(i32, u32)> {
    let mut token = ptr::null_mut();
    let mut stats = TOKEN_STATISTICS::default();
    let mut size = 0;
    // SAFETY: the caller retains the process handle. OpenProcessToken returns an owned
    // token on success; TokenStatistics writes into the fixed-size structure and size.
    unsafe {
        if OpenProcessToken(process, TOKEN_QUERY, &mut token) == 0 {
            return Err(io::Error::last_os_error());
        }
        let token = OwnedHandle::from_raw_handle(token);
        if GetTokenInformation(
            token.as_raw_handle(),
            TokenStatistics,
            ptr::from_mut(&mut stats).cast(),
            size_of::<TOKEN_STATISTICS>() as u32,
            &mut size,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    Ok((
        stats.AuthenticationId.HighPart,
        stats.AuthenticationId.LowPart,
    ))
}

#[cfg(test)]
#[path = "parent_socket_windows_tests.rs"]
mod tests;
