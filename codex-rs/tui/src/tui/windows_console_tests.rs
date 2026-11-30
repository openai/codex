#![cfg(test)]
//! Exercise native input handling in a separate process with its own Windows console.

use super::alternate_screen::AlternateScreen;
use crate::terminal_capabilities::terminal_probe::release_may_be_queued;
use pretty_assertions::assert_eq;
use std::fs::File;
use std::fs::OpenOptions;
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::process::Command;
use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows_sys::Win32::System::Console::ENABLE_MOUSE_INPUT;
use windows_sys::Win32::System::Console::FOCUS_EVENT;
use windows_sys::Win32::System::Console::FlushConsoleInputBuffer;
use windows_sys::Win32::System::Console::GetConsoleMode;
use windows_sys::Win32::System::Console::GetNumberOfConsoleInputEvents;
use windows_sys::Win32::System::Console::INPUT_RECORD;
use windows_sys::Win32::System::Console::KEY_EVENT;
use windows_sys::Win32::System::Console::SetConsoleMode;
use windows_sys::Win32::System::Console::WriteConsoleInputW;
use windows_sys::Win32::System::Threading::CREATE_NEW_CONSOLE;

const CHILD_ENV: &str = "CODEX_TUI_CONSOLE_TEST_CHILD";

fn console_mode(input: &File) -> u32 {
    let mut mode = 0;
    // SAFETY: input is an open console handle and mode points to writable storage.
    let result = unsafe { GetConsoleMode(input.as_raw_handle(), &mut mode) };
    assert_ne!(result, 0, "{}", std::io::Error::last_os_error());
    mode
}

fn private_console(test: &str) -> Option<File> {
    if std::env::var_os(CHILD_ENV).is_none() {
        let output = Command::new(std::env::current_exe().expect("test binary"))
            .args([
                "--exact",
                &format!("tui::windows_console_tests::{test}"),
                "--nocapture",
            ])
            .env(CHILD_ENV, "1")
            .creation_flags(CREATE_NEW_CONSOLE)
            .output()
            .expect("run isolated console test");
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "stdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        return None;
    }

    let input = OpenOptions::new()
        .read(true)
        .write(true)
        .open("CONIN$")
        .expect("open console input");
    Some(input)
}

#[test]
fn release_probe_preserves_console_input() {
    let Some(input) = private_console("release_probe_preserves_console_input") else {
        return;
    };
    let handle = input.as_raw_handle();
    let mut release = INPUT_RECORD {
        EventType: KEY_EVENT as u16,
        ..Default::default()
    };
    release.Event.KeyEvent.wRepeatCount = 1;
    release.Event.KeyEvent.wVirtualKeyCode = u16::from(b'X');
    release.Event.KeyEvent.uChar.UnicodeChar = u16::from(b'x');
    let mut press = release;
    press.Event.KeyEvent.bKeyDown = 1;
    let focus = INPUT_RECORD {
        EventType: FOCUS_EVENT as u16,
        ..Default::default()
    };

    assert!(release_may_be_queued(INVALID_HANDLE_VALUE));
    for (record, expected) in [(release, true), (press, false), (focus, false)] {
        // SAFETY: This test owns the console. All output parameters are writable.
        assert_ne!(unsafe { FlushConsoleInputBuffer(handle) }, 0);
        assert!(!release_may_be_queued(handle));
        let mut count = 0;
        assert_ne!(
            unsafe { WriteConsoleInputW(handle, &record, 1, &mut count) },
            0
        );
        assert_eq!(count, 1);
        let detected = release_may_be_queued(handle);
        assert_ne!(
            unsafe { GetNumberOfConsoleInputEvents(handle, &mut count) },
            0
        );
        assert_eq!((detected, count), (expected, 1));
    }
}

#[test]
fn mouse_capture_restores_console_mode_and_encoding() {
    let Some(input) = private_console("mouse_capture_restores_console_mode_and_encoding") else {
        return;
    };
    let initial_mode = console_mode(&input) & !ENABLE_MOUSE_INPUT;
    // SAFETY: input is an open console handle and initial_mode is a valid console input mode.
    let result = unsafe { SetConsoleMode(input.as_raw_handle(), initial_mode) };
    assert_ne!(result, 0, "{}", std::io::Error::last_os_error());
    let original_mode = console_mode(&input);
    assert_eq!(original_mode & ENABLE_MOUSE_INPUT, 0);
    let screen = AlternateScreen::default();
    let mut output = Vec::new();
    let mut terminal = vt100::Parser::new(
        /*rows*/ 24, /*cols*/ 80, /*scrollback_len*/ 0,
    );

    screen
        .configure_input(&mut output, /*capture_mouse*/ true)
        .unwrap();
    terminal.process(&std::mem::take(&mut output));
    assert_ne!(console_mode(&input) & ENABLE_MOUSE_INPUT, 0);
    assert_eq!(
        terminal.screen().mouse_protocol_encoding(),
        vt100::MouseProtocolEncoding::Sgr,
    );

    screen
        .configure_input(&mut output, /*capture_mouse*/ false)
        .unwrap();
    terminal.process(&output);
    assert_eq!(
        (
            console_mode(&input),
            terminal.screen().mouse_protocol_encoding()
        ),
        (original_mode, vt100::MouseProtocolEncoding::Default),
    );
}
