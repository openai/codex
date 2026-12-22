#![cfg(test)]
//! Exercise session ownership with in-memory console flags and captured reporting writes.

use self::Win32InputMode::Disabled;
use self::Win32InputMode::Enabled;
use super::InputSession;
use super::TerminalHandoff;
use super::input_record_mode;
use super::restored_input_mode;
#[cfg(windows)]
use crossterm::event::Win32InputMode;
use pretty_assertions::assert_eq;
use std::io;
use std::io::Write;

// Crossterm only exports its probe result on Windows.
#[cfg(not(windows))]
#[derive(Clone, Copy)]
pub(super) enum Win32InputMode {
    Enabled,
    Disabled,
}

const NATIVE: u32 = 0x98;
const VT_INPUT: u32 = 0x298;

fn start_framed(
    session: &mut InputSession,
    mode: u32,
    reporting: Win32InputMode,
    out: &mut impl Write,
) {
    session.begin(Some(mode), out).unwrap();
    assert!(session.prepare_for_probe(Some(input_record_mode(mode)), out));
    session.enable(reporting, out, || Ok(())).unwrap();
}

fn finish(session: &mut InputSession, out: &mut impl Write, mut mode: u32) -> u32 {
    session
        .restore(
            out,
            /*handoff*/ None,
            /*mouse_active*/ false,
            |original| {
                mode = restored_input_mode(mode, original);
                Ok(())
            },
        )
        .unwrap();
    mode
}

#[test]
fn exit_restores_reporting_for_the_original_input_reader() {
    for (initial_mode, expected_mode, expected_output) in [
        (VT_INPUT, 0x2d8, b"\x1b[?9001h\x1b[?9001h"),
        (NATIVE, 0xd8, b"\x1b[?9001h\x1b[?9001l"),
    ] {
        let mut session = InputSession::new();
        let mut out = Vec::new();
        start_framed(&mut session, initial_mode, Enabled, &mut out);
        let mode = session.reader_mode(/*mode*/ 0xd8);
        assert_eq!(mode, 0x2d8);
        assert_eq!(finish(&mut session, &mut out, mode), expected_mode);
        assert_eq!(out, expected_output);
    }
}

#[test]
fn repeated_setup_keeps_the_first_settings_until_release() {
    let mut session = InputSession::new();
    for (original, interim, expected) in [(NATIVE, VT_INPUT, 0xd8), (VT_INPUT, NATIVE, 0x2d8)] {
        let mut out = Vec::new();
        // The editor can change VT even if the initial paste probe timed out.
        session.begin(Some(original), &mut out).unwrap();
        let editor = Some(TerminalHandoff::KeepScreen);
        session
            .restore(&mut out, editor, /*mouse_active*/ false, |_| Ok(()))
            .unwrap();
        start_framed(&mut session, interim, Disabled, &mut out);
        // Setup runs again while Codex's reporting request is still visible.
        start_framed(&mut session, interim, Enabled, &mut out);

        // Preserve an unrelated flag, then let the next acquisition sample fresh settings.
        let mode = session.reader_mode(/*mode*/ 0xd8);
        assert_eq!(mode, 0x2d8);
        assert_eq!(finish(&mut session, &mut out, mode), expected);
        // A second release must leave the next reader's VT setting alone.
        assert_eq!(finish(&mut session, &mut out, interim), interim);
        assert_eq!(out, b"\x1b[?9001h\x1b[?9001h\x1b[?9001l");
    }
}

#[test]
fn failed_picker_reactivation_rolls_back_the_first_reporting_target() {
    for (initial_mode, reported) in [(NATIVE, Enabled), (VT_INPUT, Disabled)] {
        let mut session = InputSession::new();
        let mut out = Vec::new();
        start_framed(&mut session, initial_mode, reported, &mut out);
        let result = session.restore(
            &mut &mut [][..],
            Some(TerminalHandoff::Picker),
            /*mouse_active*/ false,
            |_| Ok(()),
        );
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::WriteZero);

        // The failed handoff left reporting enabled. Both readers expect it off.
        session.begin(Some(VT_INPUT), &mut out).unwrap();
        let result = session.enable(Enabled, &mut out, || {
            Err(io::ErrorKind::PermissionDenied.into())
        });
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(out, b"\x1b[?9001h\x1b[?9001h\x1b[?9001h\x1b[?9001l");

        // Rollback succeeded. Cleanup should only need to restore VT input.
        assert_eq!(finish(&mut session, &mut &mut [][..], NATIVE), initial_mode);
    }
}

#[test]
fn native_session_does_not_change_unprobed_reporting() {
    let mut session = InputSession::new();
    let mut out = Vec::new();
    // Setup stopped before claiming the console. It first becomes readable
    // on the live reader's first poll.
    assert!(!session.prepare_for_probe(/*mode*/ None, &mut out));
    session
        .enable(Disabled, &mut out, || unreachable!())
        .unwrap();
    let mode = session.reader_mode(VT_INPUT);
    assert_eq!(mode, NATIVE);
    let mode = finish(&mut session, &mut out, mode);
    assert_eq!(mode, VT_INPUT);
    assert_eq!(session.reader_mode(mode), mode);
    assert!(out.is_empty());
}

#[test]
fn late_poll_does_not_restore_mouse_capture_as_the_parent_mode() {
    for (before_capture, expected) in [
        (Some(VT_INPUT), VT_INPUT),
        (Some(NATIVE), NATIVE),
        (None, VT_INPUT),
    ] {
        let mut session = InputSession::new();
        session.begin(/*mode*/ None, &mut io::sink()).unwrap();
        assert_eq!(
            session.prepare_for_probe(before_capture, &mut io::sink()),
            before_capture == Some(NATIVE),
        );
        assert_eq!(session.reader_mode(NATIVE), NATIVE);
        // Mouse release replays the VT-on mode saved on first capture.
        let mut out = Vec::new();
        assert_eq!(finish(&mut session, &mut out, VT_INPUT), expected);
        assert!(out.is_empty());
    }
}

#[test]
fn failed_console_restore_still_restores_reporting_once() {
    let mut session = InputSession::new();
    let mut out = Vec::new();
    start_framed(&mut session, NATIVE, Disabled, &mut out);

    let result = session.restore(
        &mut out,
        /*handoff*/ None,
        /*mouse_active*/ false,
        |_| Err(io::ErrorKind::PermissionDenied.into()),
    );
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    assert_eq!(out, b"\x1b[?9001h\x1b[?9001l");
    assert_eq!(finish(&mut session, &mut out, VT_INPUT), NATIVE);
    assert_eq!(out, b"\x1b[?9001h\x1b[?9001l");
}

#[test]
fn picker_reentry_keeps_original_modes_after_both_restores_fail() {
    let mut session = InputSession::new();
    let mut out = Vec::new();
    start_framed(&mut session, NATIVE, Disabled, &mut out);
    let result = session.restore(
        &mut &mut [][..],
        Some(TerminalHandoff::Picker),
        /*mouse_active*/ false,
        |_| Err(io::ErrorKind::PermissionDenied.into()),
    );
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);

    // Both changes failed. The probe now sees Codex's own reporting mode.
    start_framed(&mut session, VT_INPUT, Enabled, &mut out);
    assert_eq!(finish(&mut session, &mut out, VT_INPUT), NATIVE);
    assert_eq!(out, b"\x1b[?9001h\x1b[?9001h\x1b[?9001h\x1b[?9001l");
}

#[derive(Default)]
struct ReportingOutput {
    bytes: Vec<u8>,
    fail_flush: bool,
}

impl Write for ReportingOutput {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.bytes.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        if std::mem::take(&mut self.fail_flush) {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        Ok(())
    }
}

#[test]
fn failed_reactivation_keeps_modifier_reports_until_the_next_editor() {
    use TerminalHandoff::KeepScreen;
    use TerminalHandoff::Picker;

    let on = b"\x1b[?9001h";
    let off = b"\x1b[?9001l";
    let editor = Some(KeepScreen);
    for (first, reported, during_handoff, on_exit) in [
        (editor, Enabled, off, on),
        (editor, Disabled, off, off),
        (Some(Picker), Enabled, on, on),
    ] {
        for fail_flush in [false, true] {
            let mut session = InputSession::new();
            let mut out = Vec::new();
            start_framed(&mut session, VT_INPUT, reported, &mut out);
            let mut sink = ReportingOutput {
                fail_flush,
                ..Default::default()
            };
            let result = session.restore(&mut sink, first, /*mouse_active*/ false, |_| Ok(()));
            assert_eq!(
                result.err().map(|err| err.kind()),
                fail_flush.then_some(io::ErrorKind::BrokenPipe)
            );
            assert_eq!(sink.bytes, during_handoff);
            out.clear();
            assert!(session.begin(Some(VT_INPUT), &mut &mut [][..]).is_err());
            assert!(session.prepare_for_probe(Some(NATIVE), &mut out));
            assert_eq!(out, on);
            out.clear();
            let result = session.enable(Enabled, &mut out, || {
                Err(io::ErrorKind::PermissionDenied.into())
            });
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
            assert_eq!(session.reader_mode(VT_INPUT), NATIVE);
            assert_eq!(out, on);

            session
                .restore(&mut out, editor, /*mouse_active*/ false, |_| Ok(()))
                .unwrap();
            assert_eq!(out, b"\x1b[?9001h\x1b[?9001l");
            out.clear();
            assert_eq!(finish(&mut session, &mut out, NATIVE), VT_INPUT);
            assert_eq!(&out, on_exit);
        }
    }
}

#[test]
fn incomplete_cleanup_rechecks_vt_after_mouse_release() {
    for mouse_active in [false, true] {
        let mut session = InputSession::new();
        let mut out = Vec::new();
        start_framed(&mut session, NATIVE, Disabled, &mut out);
        if mouse_active {
            session
                .restore(&mut out, /*handoff*/ None, mouse_active, |_| Ok(()))
                .unwrap();
        } else {
            let result = session.restore(
                &mut &mut [][..],
                /*handoff*/ None,
                mouse_active,
                |_| Ok(()),
            );
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::WriteZero);
        }

        // Releasing alternate-screen mouse capture can replay a saved VT-on mode.
        let mode = 0x2d8;
        assert_eq!(session.reader_mode(mode), mode);
        assert_eq!(finish(&mut session, &mut out, mode), 0xd8);
        assert_eq!(out, b"\x1b[?9001h\x1b[?9001l");
    }
}

#[test]
fn failed_enable_rollback_is_retried_without_selecting_framed_input() {
    let mut session = InputSession::new();
    session.begin(Some(NATIVE), &mut io::sink()).unwrap();
    // Only the enable fits. The console switch and the rollback both fail.
    let mut bytes = [0; 8];
    let result = session.enable(Disabled, &mut &mut bytes[..], || {
        Err(io::ErrorKind::PermissionDenied.into())
    });
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    assert_eq!(&bytes, b"\x1b[?9001h");
    assert_eq!(session.reader_mode(VT_INPUT), NATIVE);
    let mut out = Vec::new();
    finish(&mut session, &mut out, NATIVE);
    assert_eq!(out, b"\x1b[?9001l");
}

#[test]
fn failed_enable_flush_restores_the_probed_mode_before_returning() {
    let mut session = InputSession::new();
    let mut out = ReportingOutput {
        fail_flush: true,
        ..Default::default()
    };
    session.begin(Some(VT_INPUT), &mut out).unwrap();
    let result = session.enable(Disabled, &mut out, || {
        unreachable!("the reader must stay in record mode")
    });
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::BrokenPipe);
    assert_eq!(out.bytes, b"\x1b[?9001h\x1b[?9001l");
    finish(&mut session, &mut out, NATIVE);
    assert_eq!(out.bytes, b"\x1b[?9001h\x1b[?9001l");
}

#[test]
fn rolled_back_enabled_reports_are_suspended_for_the_next_editor() {
    let mut session = InputSession::new();
    let mut out = ReportingOutput {
        fail_flush: true,
        ..Default::default()
    };
    session.begin(Some(VT_INPUT), &mut out).unwrap();
    let result = session.enable(Enabled, &mut out, || unreachable!());
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::BrokenPipe);
    assert_eq!(out.bytes, b"\x1b[?9001h\x1b[?9001h");

    let editor = Some(TerminalHandoff::KeepScreen);
    out.bytes.clear();
    session
        .restore(&mut out, editor, /*mouse_active*/ false, |_| Ok(()))
        .unwrap();
    assert_eq!(out.bytes, b"\x1b[?9001l");
    session.begin(Some(NATIVE), &mut out).unwrap();
    assert_eq!(out.bytes, b"\x1b[?9001l\x1b[?9001h");
    // The return probe times out.
    assert_eq!(finish(&mut session, &mut out, NATIVE), VT_INPUT);
    assert_eq!(out.bytes, b"\x1b[?9001l\x1b[?9001h\x1b[?9001h");
}
