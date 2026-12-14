//! Measure an ASCII and an ambiguous character on an inactive console buffer.
//! Never activate the buffer, change console modes, or request a reply on the input stream.

use std::os::windows::io::FromRawHandle;
use std::os::windows::io::OwnedHandle;
use std::ptr::null;
use windows_sys::Win32::Foundation::GENERIC_READ;
use windows_sys::Win32::Foundation::GENERIC_WRITE;
use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows_sys::Win32::System::Console::CONSOLE_SCREEN_BUFFER_INFO;
use windows_sys::Win32::System::Console::CONSOLE_TEXTMODE_BUFFER;
use windows_sys::Win32::System::Console::CreateConsoleScreenBuffer;
use windows_sys::Win32::System::Console::GetConsoleScreenBufferInfo;
use windows_sys::Win32::System::Console::WriteConsoleW;

pub(super) fn cursor_advance() -> Option<i16> {
    // SAFETY: No inherited handles or auxiliary data. The new buffer is never made active.
    let handle = unsafe {
        CreateConsoleScreenBuffer(
            GENERIC_READ | GENERIC_WRITE,
            /*dwShareMode*/ 0,
            null(),
            CONSOLE_TEXTMODE_BUFFER,
            null(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return None;
    }
    // SAFETY: The new handle is owned only here. Close it on every return path.
    let _buffer = unsafe { OwnedHandle::from_raw_handle(handle) };
    let cursor = || {
        let mut info = CONSOLE_SCREEN_BUFFER_INFO::default();
        // SAFETY: The handle remains open and info is a writable console structure.
        (unsafe { GetConsoleScreenBufferInfo(handle, &mut info) } != 0)
            .then_some(info.dwCursorPosition)
    };
    let before = cursor()?;
    let sample = [u16::from(b'A'), '·' as u16];
    let mut written = 0;
    // SAFETY: The sample is valid UTF-16 and the output count is writable.
    if unsafe {
        WriteConsoleW(
            handle,
            sample.as_ptr(),
            sample.len() as u32,
            &mut written,
            null(),
        )
    } == 0
        || written != sample.len() as u32
    {
        return None;
    }
    let after = cursor()?;
    (before.Y == after.Y).then_some(after.X - before.X)
}
