#[cfg(windows)]
use crossterm::event::Win32InputMode;

const ENABLE_VIRTUAL_TERMINAL_INPUT: u32 = 0x0200;

#[derive(Clone, Copy)]
pub(super) enum VirtualTerminalInput {
    Enabled,
    Disabled,
}

pub(super) fn input_record_mode(mode: u32) -> u32 {
    mode & !ENABLE_VIRTUAL_TERMINAL_INPUT
}

pub(super) fn restored_input_mode(mode: u32, original: VirtualTerminalInput) -> u32 {
    match original {
        VirtualTerminalInput::Enabled => mode | ENABLE_VIRTUAL_TERMINAL_INPUT,
        VirtualTerminalInput::Disabled => input_record_mode(mode),
    }
}

#[cfg(windows)]
#[derive(Clone, Copy)]
struct InputSession {
    original_vt: VirtualTerminalInput,
    reporting: Reporting,
}

#[cfg(windows)]
#[derive(Clone, Copy)]
enum Reporting {
    Unchanged,
    Framed(Win32InputMode),
    // Keep the caller's setting across temporary handoffs, even when
    // the next framed paste probe times out.
    Suspended(Win32InputMode),
}

#[cfg(windows)]
static INPUT_SESSIONS: std::sync::Mutex<Vec<InputSession>> = std::sync::Mutex::new(Vec::new());

#[cfg(windows)]
fn current_input_mode() -> Option<(windows_sys::Win32::Foundation::HANDLE, u32)> {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Console::GetConsoleMode;
    use windows_sys::Win32::System::Console::GetStdHandle;
    use windows_sys::Win32::System::Console::STD_INPUT_HANDLE;

    let handle = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
    if handle == INVALID_HANDLE_VALUE || handle.is_null() {
        return None;
    }

    let mut mode = 0;
    if unsafe { GetConsoleMode(handle, &mut mode) } == 0 {
        return None;
    }

    Some((handle, mode))
}

#[cfg(windows)]
pub(super) fn set_input_record_mode() -> std::io::Result<()> {
    use windows_sys::Win32::System::Console::SetConsoleMode;

    let Some((handle, mode)) = current_input_mode() else {
        return Ok(());
    };
    let requested_mode = input_record_mode(mode);
    if requested_mode != mode && unsafe { SetConsoleMode(handle, requested_mode) } == 0 {
        return Err(std::io::Error::last_os_error());
    }

    let original = if mode & ENABLE_VIRTUAL_TERMINAL_INPUT != 0 {
        VirtualTerminalInput::Enabled
    } else {
        VirtualTerminalInput::Disabled
    };
    let mut sessions = INPUT_SESSIONS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if sessions
        .last()
        .is_some_and(|s| matches!(s.reporting, Reporting::Suspended(_)))
    {
        // Resume Codex's modifier reports even if the next probe times out.
        // The saved mode belongs to the caller, not the resumed reader.
        set_reporting(Win32InputMode::Enabled)?;
    } else {
        sessions.push(InputSession {
            original_vt: original,
            reporting: Reporting::Unchanged,
        });
    }
    Ok(())
}

#[cfg(windows)]
fn set_reporting(mode: Win32InputMode) -> std::io::Result<()> {
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    out.write_all(match mode {
        Win32InputMode::Enabled => b"\x1b[?9001h",
        Win32InputMode::Disabled => b"\x1b[?9001l",
    })?;
    out.flush()
}

// StartupDraft takes input as soon as the terminal is initialized. Use the
// persistent event reader for the mode reports so it keeps ownership of late
// replies and queues unrelated typeahead for the draft.
#[cfg(windows)]
pub(super) fn negotiate_framed_paste() {
    let result = crate::terminal_capabilities::terminal_probe::prepare_framed_paste()
        .and_then(|mode| mode.map(enable_framed_paste).transpose());
    if let Err(err) = result {
        tracing::debug!(%err, "failed to enable framed paste");
    }
}

// With VT input alone Shift+Enter can arrive as a plain carriage return.
// Enable Win32 key reports before switching the console to VT input.
#[cfg(windows)]
fn enable_framed_paste(original: Win32InputMode) -> std::io::Result<()> {
    use windows_sys::Win32::System::Console::SetConsoleMode;
    let mut sessions = INPUT_SESSIONS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(session) = sessions.last_mut() else {
        return Ok(());
    };
    let Some((handle, mode)) = current_input_mode() else {
        return Ok(());
    };
    set_reporting(Win32InputMode::Enabled)?;
    if unsafe { SetConsoleMode(handle, mode | ENABLE_VIRTUAL_TERMINAL_INPUT) } == 0 {
        let err = std::io::Error::last_os_error();
        set_reporting(original)?;
        return Err(err);
    }
    session.reporting = match session.reporting {
        Reporting::Unchanged => Reporting::Framed(original),
        Reporting::Framed(saved) | Reporting::Suspended(saved) => Reporting::Framed(saved),
    };
    Ok(())
}

#[cfg(windows)]
pub(crate) fn framed_paste_enabled() -> bool {
    INPUT_SESSIONS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .last()
        .is_some_and(|session| matches!(session.reporting, Reporting::Framed(_)))
}

#[cfg(windows)]
pub(super) fn ensure_input_mode() -> std::io::Result<()> {
    use windows_sys::Win32::System::Console::SetConsoleMode;

    let Some((handle, mode)) = current_input_mode() else {
        return Ok(());
    };
    let sessions = INPUT_SESSIONS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let requested_mode = if sessions
        .last()
        .is_some_and(|s| matches!(s.reporting, Reporting::Framed(_)))
    {
        mode | ENABLE_VIRTUAL_TERMINAL_INPUT
    } else {
        input_record_mode(mode)
    };
    if requested_mode != mode && unsafe { SetConsoleMode(handle, requested_mode) } == 0 {
        return Err(std::io::Error::last_os_error());
    }

    Ok(())
}

/// Temporary handoffs retain only sessions with a saved reporting mode.
#[cfg(windows)]
pub(super) fn restore_input_mode(handoff: Option<super::TerminalHandoff>) -> std::io::Result<()> {
    use windows_sys::Win32::System::Console::SetConsoleMode;

    let mut original_modes = INPUT_SESSIONS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(original) = original_modes.last_mut() else {
        return Ok(());
    };
    if let Some((handle, mode)) = current_input_mode() {
        let requested_mode = restored_input_mode(mode, original.original_vt);
        if requested_mode != mode && unsafe { SetConsoleMode(handle, requested_mode) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    // ConPTY can report mode 9001 as set even when applications receive ordinary
    // VT input. Explicitly enabling it breaks Enter and Backspace in VT editors.
    // See https://github.com/microsoft/terminal/issues/17737.
    if let Reporting::Framed(saved) | Reporting::Suspended(saved) = original.reporting {
        if let Some(handoff) = handoff {
            set_reporting(match handoff {
                super::TerminalHandoff::KeepScreen => Win32InputMode::Disabled,
                super::TerminalHandoff::Picker | super::TerminalHandoff::Restore => saved,
            })?;
            original.reporting = Reporting::Suspended(saved);
            return Ok(());
        }
        set_reporting(saved)?;
    }
    original_modes.pop();
    Ok(())
}

/// A startup picker must leave pending edits with the draft. An editor can discard stale keys.
#[cfg(windows)]
pub(super) fn prepare_input_handoff(handoff: super::TerminalHandoff) -> std::io::Result<()> {
    use std::time::Duration;

    if matches!(handoff, super::TerminalHandoff::Picker) {
        // Let the paused worker release the reader. Finishing a frame may
        // queue a paste or an expired Escape. Poll leaves it for the draft.
        let budget = Duration::from_millis(/*millis*/ 10);
        if !crossterm::event::prepare_windows_input_handoff(budget)? {
            return Err(std::io::ErrorKind::WouldBlock.into());
        }
        // Poll can start a new frame. Recheck without reading ahead, and
        // retry if descheduled: a fresh Escape could otherwise expire in the
        // final check and queue a cancellation after the poll (20 ms timeout).
        let start = std::time::Instant::now();
        if crossterm::event::poll(Duration::ZERO)?
            || !crossterm::event::prepare_windows_input_handoff(Duration::ZERO)?
            || start.elapsed() >= budget
        {
            return Err(std::io::ErrorKind::WouldBlock.into());
        }
        return Ok(());
    }
    if !crossterm::event::prepare_windows_input_handoff(Duration::from_secs(/*secs*/ 1))? {
        return Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "terminal input is incomplete; finish the paste before opening the editor",
        ));
    }
    if matches!(handoff, super::TerminalHandoff::KeepScreen) {
        // An Enter decoded alongside Ctrl+G survives FlushConsoleInputBuffer.
        // Discard it only after the editor handoff succeeds.
        crossterm::event::discard_buffered_input()?;
    }
    Ok(())
}
