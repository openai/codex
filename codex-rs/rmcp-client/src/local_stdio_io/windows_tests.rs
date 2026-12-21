//! Checks data transfer and access rights on the pipe endpoints inherited by a helper.

#![cfg(test)]

use std::io;
use std::io::Read;
use std::io::Write;
use std::os::windows::io::AsRawHandle;
use std::ptr;
use std::time::Duration;

use pretty_assertions::assert_eq;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::time::timeout;
use windows_sys::Win32::System::Pipes::GetNamedPipeHandleStateW;

use super::Direction;
use super::PipeSecurity;
use super::connected_pipe;

#[test]
fn first_transfer_succeeds_in_both_directions() -> io::Result<()> {
    // Defer polling IOCP until after the child has connected and written.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let _guard = runtime.enter();
    let security = PipeSecurity::new()?;
    let transfer_timeout = Duration::from_secs(5);

    let (mut stdout, mut child_stdout) = connected_pipe(Direction::ChildWrites, &security)?;
    child_stdout.write_all(b"out")?;
    let mut output = [0; 3];
    runtime.block_on(timeout(transfer_timeout, stdout.read_exact(&mut output)))??;
    assert_eq!(&output, b"out");

    let (mut stdin, mut child_stdin) = connected_pipe(Direction::ChildReads, &security)?;
    runtime.block_on(timeout(transfer_timeout, stdin.write_all(b"in")))??;
    let mut input = [0; 2];
    child_stdin.read_exact(&mut input)?;
    assert_eq!(&input, b"in");
    Ok(())
}

#[test]
fn child_can_read_output_pipe_mode() -> io::Result<()> {
    let runtime = tokio::runtime::Runtime::new()?;
    let _guard = runtime.enter();
    let (_server, child) = connected_pipe(Direction::ChildWrites, &PipeSecurity::new()?)?;
    let mut mode = 0;
    // SAFETY: the file owns a live pipe handle and mode is writable for the call.
    if unsafe {
        GetNamedPipeHandleStateW(
            child.as_raw_handle(),
            &mut mode,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            /*nmaxusernamesize*/ 0,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
