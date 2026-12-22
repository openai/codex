#![cfg(test)]
//! Exercise native input handling in a separate process with its own Windows console.

use super::TuiEvent;
use super::alternate_screen::AlternateScreen;
use crate::app_event_sender::AppEventSender;
use crate::bottom_pane::ChatComposer;
use crate::bottom_pane::InputResult;
use crate::terminal_capabilities::terminal_probe::release_may_be_queued;
use crossterm::event::Event;
use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyModifiers;
use futures::StreamExt;
use pretty_assertions::assert_eq;
use std::fs::File;
use std::fs::OpenOptions;
use std::io::Write;
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::process::Command;
use std::time::Duration;
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows_sys::Win32::System::Console::ENABLE_MOUSE_INPUT;
use windows_sys::Win32::System::Console::ENABLE_VIRTUAL_TERMINAL_INPUT;
use windows_sys::Win32::System::Console::FOCUS_EVENT;
use windows_sys::Win32::System::Console::FlushConsoleInputBuffer;
use windows_sys::Win32::System::Console::GetConsoleMode;
use windows_sys::Win32::System::Console::GetNumberOfConsoleInputEvents;
use windows_sys::Win32::System::Console::GetStdHandle;
use windows_sys::Win32::System::Console::INPUT_RECORD;
use windows_sys::Win32::System::Console::KEY_EVENT;
use windows_sys::Win32::System::Console::STD_INPUT_HANDLE;
use windows_sys::Win32::System::Console::SetConsoleMode;
use windows_sys::Win32::System::Console::SetStdHandle;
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

fn run_console_test(test: &str, child: &str) -> String {
    let output = Command::new(std::env::current_exe().expect("test binary"))
        .args([
            "--exact",
            &format!("tui::windows_console_tests::{test}"),
            "--nocapture",
        ])
        .env(CHILD_ENV, child)
        .creation_flags(CREATE_NEW_CONSOLE)
        .output()
        .expect("run isolated console test");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "stdout: {stdout}\nstderr: {}",
        String::from_utf8_lossy(&output.stderr),
    );
    stdout
}

fn private_console(test: &str) -> Option<File> {
    if std::env::var_os(CHILD_ENV).is_none() {
        run_console_test(test, /*child*/ "default");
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

struct InputConsole {
    input: File,
    original: HANDLE,
}

impl InputConsole {
    fn new(test: &str) -> Option<Self> {
        let input = private_console(test)?;
        // SAFETY: this isolated process owns the console until the handle is restored.
        let original = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
        assert_ne!(
            unsafe { SetStdHandle(STD_INPUT_HANDLE, input.as_raw_handle()) },
            0
        );
        Some(Self { input, original })
    }

    fn framed(test: &str) -> Option<Self> {
        let console = Self::new(test)?;
        super::windows_console::set_input_record_mode().unwrap();
        console.inject("\x1b[?2004;1$y\x1b[?9001;2$y");
        super::windows_console::negotiate_framed_paste();
        assert!(super::windows_console::framed_paste_enabled());
        Some(console)
    }

    fn inject(&self, text: &str) {
        let records: Vec<_> = text
            .encode_utf16()
            .map(|unit| {
                let mut record = INPUT_RECORD {
                    EventType: KEY_EVENT as u16,
                    ..Default::default()
                };
                record.Event.KeyEvent.bKeyDown = 1;
                record.Event.KeyEvent.wRepeatCount = 1;
                record.Event.KeyEvent.uChar.UnicodeChar = unit;
                if unit == u16::from(b'\r') {
                    record.Event.KeyEvent.wVirtualKeyCode = 0x0d; // VK_RETURN
                }
                record
            })
            .collect();
        let mut written = 0;
        // SAFETY: the input handle and record storage are valid for this synchronous write.
        assert_ne!(
            unsafe {
                WriteConsoleInputW(
                    self.input.as_raw_handle(),
                    records.as_ptr(),
                    records.len() as u32,
                    &mut written,
                )
            },
            0
        );
        assert_eq!(written as usize, records.len());
    }

    fn assert_batch_decoded(&self) {
        let mut pending = 0;
        // SAFETY: the console handle is valid and pending is writable.
        assert_ne!(
            unsafe { GetNumberOfConsoleInputEvents(self.input.as_raw_handle(), &mut pending) },
            0
        );
        assert_eq!(pending, 0, "Crossterm must own the rest of the input batch");
    }
}

impl Drop for InputConsole {
    fn drop(&mut self) {
        let _ = super::windows_console::restore_input_mode(/*handoff*/ None);
        // SAFETY: restore the original standard handle before the console file closes.
        unsafe { SetStdHandle(STD_INPUT_HANDLE, self.original) };
    }
}

async fn next_input(events: &mut super::TuiEventStream) -> Event {
    tokio::time::timeout(Duration::from_secs(/*secs*/ 2), async {
        loop {
            match events.next().await.expect("TUI input stream ended") {
                TuiEvent::Key(key) => break Event::Key(key),
                TuiEvent::Paste(text) => break Event::Paste(text),
                _ => {}
            }
        }
    })
    .await
    .expect("timed out waiting for console input")
}

#[tokio::test(flavor = "current_thread")]
async fn fullscreen_editor_restores_vt_after_mouse_release() {
    let Some(console) = InputConsole::new("fullscreen_editor_restores_vt_after_mouse_release")
    else {
        return;
    };
    let handle = console.input.as_raw_handle();
    let mut tui = super::test_support::make_test_tui().unwrap();
    for original in [0x98, 0x298] {
        // SAFETY: this process owns the console and both modes are valid for its input handle.
        assert_ne!(unsafe { SetConsoleMode(handle, original) }, 0);
        super::windows_console::set_input_record_mode().unwrap();
        // SAFETY: simulate framed paste setting VT on the same open handle before mouse capture.
        assert_ne!(unsafe { SetConsoleMode(handle, 0x298) }, 0);
        tui.set_owned_screen(/*owned*/ true).unwrap();
        assert!(super::ALTERNATE_SCREEN.is_mouse_active());

        tui.with_restored(super::TerminalHandoff::KeepScreen, || async {
            assert!(super::ALTERNATE_SCREEN.is_active());
            assert!(!super::ALTERNATE_SCREEN.is_mouse_active());
            assert_eq!(
                console_mode(&console.input) & ENABLE_VIRTUAL_TERMINAL_INPUT,
                original & ENABLE_VIRTUAL_TERMINAL_INPUT,
            );
            Ok::<_, std::io::Error>(())
        })
        .await
        .unwrap();

        tui.set_owned_screen(/*owned*/ false).unwrap();
        super::windows_console::restore_input_mode(/*handoff*/ None).unwrap();
    }
}

#[tokio::test(flavor = "current_thread")]
async fn editor_handoff_preserves_partial_paste_and_discards_queued_enter() {
    let test = "editor_handoff_preserves_partial_paste_and_discards_queued_enter";
    let Ok(report) = std::env::var(CHILD_ENV) else {
        // Only an inherited VT reader should get reporting back on after exit.
        for (case, restore) in [("1", 'l'), ("2", 'l'), ("vt:1", 'h'), ("vt:2", 'l')] {
            let output = run_console_test(test, case);
            let (first, rest) = output.split_once("editor started").unwrap();
            let (second, exit) = rest.split_once("editor restarted").unwrap();
            let (before_probe, _) = second.split_once("\x1b[?9001$p").unwrap();
            assert!(before_probe.contains("\x1b[?9001h"), "{before_probe:?}");
            let (_, cleanup) = exit.split_once("exiting").unwrap();
            let (cleanup, _) = cleanup.split_once("exited").unwrap();
            for (output, expected) in [(first, 'l'), (second, 'l'), (cleanup, restore)] {
                let (_, last_report) = output.rsplit_once("\x1b[?9001").unwrap();
                assert!(last_report.starts_with(expected), "{output:?}");
            }
        }
        return;
    };
    let console = InputConsole::new(test).unwrap();
    let (original, report) = match report.strip_prefix("vt:") {
        Some(report) => (0x298, report),
        None => (0x98, report.as_str()),
    };
    // SAFETY: pin the original reader before Codex claims this process's private console.
    assert_ne!(
        unsafe { SetConsoleMode(console.input.as_raw_handle(), original) },
        0
    );
    super::windows_console::set_input_record_mode().unwrap();
    console.inject(&format!("\x1b[?2004;1$y\x1b[?9001;{report}$y"));
    super::windows_console::negotiate_framed_paste();
    let mut tui = super::test_support::make_test_tui().unwrap();
    let framed_mode = console_mode(&console.input);
    assert_ne!(framed_mode & ENABLE_VIRTUAL_TERMINAL_INPUT, 0);
    let mut events = tui.input_stream();
    let open_editor = KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL);
    console.inject("\x07\x1b[200~first\n");
    assert_eq!(next_input(&mut events).await, Event::Key(open_editor));
    console.assert_batch_decoded();
    let result: std::io::Result<()> = tui
        .with_restored(super::TerminalHandoff::KeepScreen, || async {
            panic!("an editor must not receive an incomplete input frame")
        })
        .await;
    assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::TimedOut);
    assert_eq!(console_mode(&console.input), framed_mode);
    assert!(super::windows_console::framed_paste_enabled());

    console.inject("last\x1b[201~x");
    assert_eq!(
        next_input(&mut events).await,
        Event::Paste("first\nlast".to_string())
    );
    assert_eq!(
        next_input(&mut events).await,
        Event::Key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE))
    );

    // Retry with Enter already decoded behind Ctrl+G. A console flush alone
    // cannot remove this Enter, so it would submit the edited draft.
    console.inject("\x07\r");
    assert_eq!(next_input(&mut events).await, Event::Key(open_editor));
    console.assert_batch_decoded();
    // Both the redraw that schedules the launch and the wait for its dispatch
    // must leave the next key with Crossterm.
    for _ in 0..2 {
        tui.frame_requester().schedule_frame();
        let frame = tokio::time::timeout(
            Duration::from_secs(/*secs*/ 2),
            events.next_event(/*draw_only*/ true),
        )
        .await
        .unwrap();
        assert!(
            matches!(
                frame,
                Some(crate::tui::TerminalInput::Event(
                    TuiEvent::Draw | TuiEvent::Resize(_)
                ))
            ),
            "queued key reached the draft before launch: {frame:?}"
        );
    }
    tui.set_owned_screen(/*owned*/ true).unwrap();
    assert!(tui.is_alt_screen_active());
    assert!(super::ALTERNATE_SCREEN.is_mouse_active());
    let edited = tui
        .with_restored(super::TerminalHandoff::KeepScreen, || async {
            assert!(super::ALTERNATE_SCREEN.is_active());
            assert!(!super::ALTERNATE_SCREEN.is_mouse_active());
            assert_eq!(
                console_mode(&console.input) & ENABLE_VIRTUAL_TERMINAL_INPUT,
                original & ENABLE_VIRTUAL_TERMINAL_INPUT
            );
            writeln!(std::io::stdout(), "editor started")?;
            Ok::<_, std::io::Error>("edited".to_string())
        })
        .await
        .unwrap();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut composer = ChatComposer::new(
        /*has_input_focus*/ true,
        AppEventSender::new(tx),
        /*enhanced_keys_supported*/ false,
        String::new(),
        /*disable_paste_burst*/ true,
    );
    composer.apply_external_edit(edited);
    console.inject("!");
    let key = next_input(&mut events).await.as_key_event().unwrap();
    let (result, _) = composer.handle_key_event(key);
    assert_eq!(result, InputResult::None, "stale Enter submitted the draft");
    assert_eq!(composer.current_text(), "edited!");
    console.inject("\r");
    let key = next_input(&mut events).await.as_key_event().unwrap();
    let (result, _) = composer.handle_key_event(key);
    let InputResult::Submitted { text, .. } = result else {
        panic!("fresh Enter must submit the draft");
    };
    assert_eq!(text, "edited!");

    // This console never answers resume probes. Even after a picker restores
    // reporting, the next editor must get ordinary input and exit must restore it.
    drop(events);
    startup_handoff_tests::startup_pump(&tui)
        .with_picker(&mut tui, || async { Ok(()) })
        .await
        .unwrap();
    tui.with_restored(super::TerminalHandoff::KeepScreen, || async {
        writeln!(std::io::stdout(), "editor restarted")
    })
    .await
    .unwrap();
    writeln!(std::io::stdout(), "exiting").unwrap();
    super::restore_after_exit_with_events(Some(&tui.event_broker)).unwrap();
    writeln!(std::io::stdout(), "exited").unwrap();
}

#[path = "windows_startup_handoff_tests.rs"]
mod startup_handoff_tests;
