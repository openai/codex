//! IOCP-backed MCP pipes with private, preconnected child endpoints.

use std::fs::File;
use std::fs::OpenOptions;
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::FromRawHandle;
use std::os::windows::io::IntoRawHandle;
use std::os::windows::io::OwnedHandle;
use std::ptr;

use codex_utils_pty::ChildStdin;
use codex_utils_pty::Command;
use tokio::net::windows::named_pipe::NamedPipeServer;
use uuid::Uuid;
use windows_sys::Win32::Foundation::GENERIC_WRITE;
use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
use windows_sys::Win32::Security::Authorization::SDDL_REVISION_1;
use windows_sys::Win32::Security::PSECURITY_DESCRIPTOR;
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_FIRST_PIPE_INSTANCE;
use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OVERLAPPED;
use windows_sys::Win32::Storage::FileSystem::FILE_READ_ATTRIBUTES;
use windows_sys::Win32::Storage::FileSystem::PIPE_ACCESS_INBOUND;
use windows_sys::Win32::Storage::FileSystem::PIPE_ACCESS_OUTBOUND;
use windows_sys::Win32::Storage::FileSystem::SECURITY_IDENTIFICATION;
use windows_sys::Win32::Storage::FileSystem::SECURITY_SQOS_PRESENT;
use windows_sys::Win32::System::Pipes::CreateNamedPipeW;
use windows_sys::Win32::System::Pipes::PIPE_READMODE_BYTE;
use windows_sys::Win32::System::Pipes::PIPE_REJECT_REMOTE_CLIENTS;
use windows_sys::Win32::System::Pipes::PIPE_TYPE_BYTE;
use windows_sys::Win32::System::Pipes::PIPE_WAIT;

pub(super) struct Stdio {
    pub(super) stdin: NamedPipeServer,
    pub(super) stdout: NamedPipeServer,
    pub(super) stderr: NamedPipeServer,
}

impl Stdio {
    pub(super) fn configure(command: &mut Command) -> io::Result<Self> {
        let security = PipeSecurity::new()?;
        let (stdin, child_stdin) = connected_pipe(Direction::ChildReads, &security)?;
        let (stdout, child_stdout) = connected_pipe(Direction::ChildWrites, &security)?;
        let (stderr, child_stderr) = connected_pipe(Direction::ChildWrites, &security)?;
        command
            .stdin(ChildStdin::File(child_stdin.into()))
            .stdout_handle(child_stdout.into())
            .stderr_handle(child_stderr.into());
        Ok(Self {
            stdin,
            stdout,
            stderr,
        })
    }
}

enum Direction {
    ChildReads,
    ChildWrites,
}

fn connected_pipe(
    direction: Direction,
    security: &PipeSecurity,
) -> io::Result<(NamedPipeServer, File)> {
    let name = format!(r"\\.\pipe\codex-mcp-{}", Uuid::new_v4().simple());
    let wide_name: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    let mut client = OpenOptions::new();
    client.security_qos_flags(SECURITY_IDENTIFICATION | SECURITY_SQOS_PRESENT);
    let server_access = match direction {
        Direction::ChildReads => {
            client.read(true);
            PIPE_ACCESS_OUTBOUND
        }
        Direction::ChildWrites => {
            // Helpers can query the blocking mode of their stdout and stderr pipes.
            client.access_mode(GENERIC_WRITE | FILE_READ_ATTRIBUTES);
            PIPE_ACCESS_INBOUND
        }
    };
    let attributes = SECURITY_ATTRIBUTES {
        nLength: u32::try_from(size_of::<SECURITY_ATTRIBUTES>()).map_err(io::Error::other)?,
        lpSecurityDescriptor: security.0,
        bInheritHandle: 0,
    };
    // Tokio's ServerOptions registers the pipe immediately. Mio can then issue a
    // read while the pipe is still listening and deliver ERROR_PIPE_LISTENING
    // after the child connects. Open the child endpoint before registration.
    // SAFETY: The NUL-terminated name, attributes and descriptor outlive the call.
    let handle = unsafe {
        CreateNamedPipeW(
            wide_name.as_ptr(),
            server_access | FILE_FLAG_FIRST_PIPE_INSTANCE | FILE_FLAG_OVERLAPPED,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            /*nmaxinstances*/ 1,
            /*noutbuffersize*/ 65_536,
            /*ninbuffersize*/ 65_536,
            /*ndefaulttimeout*/ 0,
            &attributes,
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: CreateNamedPipeW transferred ownership of a valid handle.
    let server = unsafe { OwnedHandle::from_raw_handle(handle) };
    let child = client.open(&name)?;
    // SAFETY: Tokio takes sole ownership of the connected, overlapped server.
    let server = unsafe { NamedPipeServer::from_raw_handle(server.into_raw_handle()) }?;
    Ok((server, child))
}

struct PipeSecurity(PSECURITY_DESCRIPTOR);

impl PipeSecurity {
    fn new() -> io::Result<Self> {
        // Only the pipe owner and SYSTEM can open the single local instance.
        let sddl: Vec<u16> = "D:P(A;;GA;;;SY)(A;;GA;;;OW)"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let mut descriptor = ptr::null_mut();
        // SAFETY: sddl is NUL-terminated and descriptor is a valid writable out
        // pointer. On success Windows transfers a LocalFree-owned allocation.
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                ptr::null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(descriptor))
    }
}

impl Drop for PipeSecurity {
    fn drop(&mut self) {
        // SAFETY: this is the sole owner of the successful SDDL conversion's
        // allocation; no pipe creation call retains a pointer to it.
        if !unsafe { LocalFree(self.0) }.is_null() {
            tracing::warn!(
                "Failed to release MCP pipe security descriptor: {}",
                io::Error::last_os_error()
            );
        }
    }
}

#[cfg(test)]
#[path = "windows_tests.rs"]
mod tests;
