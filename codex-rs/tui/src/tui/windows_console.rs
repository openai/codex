use super::TerminalHandoff;
#[cfg(windows)]
use crossterm::event::Win32InputMode;
use std::io;
use std::io::Write;
#[cfg(all(test, not(windows)))]
use tests::Win32InputMode;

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

enum Reader {
    Inactive,
    // Record setup ran, but restoring modifier reports needs a retry.
    Resuming,
    Records,
    Framed,
}

// The picker and editor borrow the same terminal. Keep its original settings
// across repeated setup and failed handoffs until cleanup succeeds.
struct InputSession {
    reader: Reader,
    original_vt: Option<VirtualTerminalInput>,
    reporting: Reporting,
}

enum Reporting {
    Unchanged,
    Restore(Win32InputMode),
    // A temporary handoff must keep the caller's setting even if the
    // resume probe times out or switching back to framed input fails.
    Suspended(Win32InputMode),
}

#[cfg(windows)]
static INPUT_SESSION: std::sync::Mutex<InputSession> = std::sync::Mutex::new(InputSession::new());

#[cfg(windows)]
fn input_session() -> std::sync::MutexGuard<'static, InputSession> {
    INPUT_SESSION
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(windows)]
fn current_input_mode() -> io::Result<(windows_sys::Win32::Foundation::HANDLE, u32)> {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Console::GetConsoleMode;
    use windows_sys::Win32::System::Console::GetStdHandle;
    use windows_sys::Win32::System::Console::STD_INPUT_HANDLE;

    let handle = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    if handle.is_null() {
        return Err(io::ErrorKind::NotConnected.into());
    }

    let mut mode = 0;
    if unsafe { GetConsoleMode(handle, &mut mode) } == 0 {
        return Err(io::Error::last_os_error());
    }

    Ok((handle, mode))
}

#[cfg(windows)]
fn set_mode_if_changed(
    handle: windows_sys::Win32::Foundation::HANDLE,
    mode: u32,
    requested: u32,
) -> io::Result<()> {
    use windows_sys::Win32::System::Console::SetConsoleMode;
    if requested != mode && unsafe { SetConsoleMode(handle, requested) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(windows)]
pub(super) fn set_input_record_mode() -> io::Result<()> {
    let mut out = io::stdout().lock();
    let mut session = input_session();
    let console = current_input_mode().ok();
    let records = console.map_or(Ok(()), |(handle, mode)| {
        set_mode_if_changed(handle, mode, input_record_mode(mode))
    });
    let reporting = session.begin(console.map(|(_, mode)| mode), &mut out);
    records.and(reporting)
}

fn vt_input(mode: u32) -> VirtualTerminalInput {
    if mode & ENABLE_VIRTUAL_TERMINAL_INPUT != 0 {
        VirtualTerminalInput::Enabled
    } else {
        VirtualTerminalInput::Disabled
    }
}

fn set_reporting(out: &mut impl Write, mode: Win32InputMode) -> io::Result<()> {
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
    let ready = {
        let mut out = io::stdout().lock();
        input_session().prepare_for_probe(current_input_mode().ok().map(|(_, mode)| mode), &mut out)
    };
    if !ready {
        let _ = ensure_input_mode();
        return;
    }
    let result = crate::terminal_capabilities::terminal_probe::prepare_framed_paste()
        .and_then(|mode| mode.map(enable_framed_paste).transpose());
    if let Err(err) = result {
        tracing::debug!(%err, "failed to enable framed paste");
    }
}

// With VT input alone Shift+Enter can arrive as a plain carriage return.
// Enable Win32 key reports before switching the console to VT input.
#[cfg(windows)]
fn enable_framed_paste(reported: Win32InputMode) -> std::io::Result<()> {
    let mut out = io::stdout().lock();
    let mut session = input_session();
    let Ok((handle, mode)) = current_input_mode() else {
        return Ok(());
    };
    session.enable(reported, &mut out, || {
        set_mode_if_changed(handle, mode, mode | ENABLE_VIRTUAL_TERMINAL_INPUT)
    })
}

#[cfg(windows)]
pub(crate) fn framed_paste_enabled() -> bool {
    matches!(input_session().reader, Reader::Framed)
}

#[cfg(windows)]
pub(super) fn ensure_input_mode() -> io::Result<()> {
    let mut session = input_session();
    let Ok((handle, mode)) = current_input_mode() else {
        return Ok(());
    };
    set_mode_if_changed(handle, mode, session.reader_mode(mode))
}

#[cfg(windows)]
pub(super) fn restore_input_mode(handoff: Option<TerminalHandoff>) -> io::Result<()> {
    let mut out = io::stdout().lock();
    let mouse_active = super::ALTERNATE_SCREEN.is_mouse_active();
    input_session().restore(&mut out, handoff, mouse_active, |original| {
        let (handle, mode) = current_input_mode()?;
        set_mode_if_changed(handle, mode, restored_input_mode(mode, original))
    })
}

impl InputSession {
    const fn new() -> Self {
        Self {
            reader: Reader::Inactive,
            original_vt: None,
            reporting: Reporting::Unchanged,
        }
    }

    fn begin(&mut self, mode: Option<u32>, out: &mut impl Write) -> io::Result<()> {
        self.original_vt = self.original_vt.or(mode.map(vt_input));
        // Resume modified keys before the probe, which can time out.
        if matches!(self.reader, Reader::Inactive | Reader::Resuming)
            && !matches!(self.reporting, Reporting::Unchanged)
        {
            self.reader = Reader::Resuming;
            set_reporting(out, Win32InputMode::Enabled)?;
        }
        self.reader = Reader::Records;
        Ok(())
    }

    // Reclaim input before mouse capture if set_modes failed early. Only
    // probe if setup already reached native records with paste enabled.
    fn prepare_for_probe(&mut self, mode: Option<u32>, out: &mut impl Write) -> bool {
        let ready = match self.reader {
            Reader::Framed => return false,
            Reader::Inactive => false,
            Reader::Resuming | Reader::Records => true,
        };
        if self.begin(mode, out).is_err() {
            self.reader = Reader::Records;
            return false;
        }
        ready && mode.is_some_and(|mode| mode & ENABLE_VIRTUAL_TERMINAL_INPUT == 0)
    }

    fn enable(
        &mut self,
        reported: Win32InputMode,
        out: &mut impl Write,
        enable_vt: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        if !matches!(self.reader, Reader::Records) {
            return Ok(());
        }
        // ConPTY can report 9001 as enabled for its own transport. Reasserting
        // it for a native caller makes the next VT app receive raw key reports.
        let original = match self.original_vt {
            Some(VirtualTerminalInput::Enabled) => reported,
            Some(VirtualTerminalInput::Disabled) => Win32InputMode::Disabled,
            None => return Ok(()),
        };
        // A failed handoff can leave our own setting visible to the next probe.
        if matches!(self.reporting, Reporting::Unchanged) {
            self.reporting = Reporting::Restore(original);
        }
        let result = set_reporting(out, Win32InputMode::Enabled).and_then(|()| enable_vt());
        if result.is_ok() {
            self.reader = Reader::Framed;
            if let Reporting::Suspended(saved) = self.reporting {
                self.reporting = Reporting::Restore(saved);
            }
        } else if let Reporting::Restore(saved) = self.reporting
            && set_reporting(out, saved).is_ok()
            // Reports restored to enabled still need suspending for the next editor.
            && matches!(saved, Win32InputMode::Disabled)
        {
            self.reporting = Reporting::Unchanged;
        }
        result
    }

    fn reader_mode(&mut self, mode: u32) -> u32 {
        match self.reader {
            Reader::Inactive => mode,
            Reader::Resuming | Reader::Records => {
                // A late read may see mouse capture's VT-off mode. Only assume
                // ownership here if polling actually needs to clear the flag.
                if mode & ENABLE_VIRTUAL_TERMINAL_INPUT != 0 {
                    self.original_vt
                        .get_or_insert(VirtualTerminalInput::Enabled);
                }
                input_record_mode(mode)
            }
            Reader::Framed => mode | ENABLE_VIRTUAL_TERMINAL_INPUT,
        }
    }

    fn restore_reporting(
        &mut self,
        out: &mut impl Write,
        handoff: Option<TerminalHandoff>,
    ) -> io::Result<()> {
        let (Reporting::Restore(saved) | Reporting::Suspended(saved)) = self.reporting else {
            return Ok(());
        };
        match handoff {
            Some(TerminalHandoff::KeepScreen) => {
                // Win32 reports can break Enter and Backspace in a VT editor.
                // Even a failed flush may have disabled them.
                self.reporting = Reporting::Suspended(saved);
                set_reporting(out, Win32InputMode::Disabled)
            }
            Some(TerminalHandoff::Picker | TerminalHandoff::Restore) => {
                let result = set_reporting(out, saved);
                // A failed restore to disabled still needs rollback. Enabled
                // reports must remain under our control for the next editor.
                self.reporting = if result.is_ok() || matches!(saved, Win32InputMode::Enabled) {
                    Reporting::Suspended(saved)
                } else {
                    Reporting::Restore(saved)
                };
                result
            }
            None => {
                set_reporting(out, saved)?;
                self.reporting = Reporting::Unchanged;
                Ok(())
            }
        }
    }

    fn restore(
        &mut self,
        out: &mut impl Write,
        handoff: Option<TerminalHandoff>,
        mouse_active: bool,
        restore_vt: impl FnOnce(VirtualTerminalInput) -> io::Result<()>,
    ) -> io::Result<()> {
        self.reader = Reader::Inactive;
        let vt = self.original_vt.map(restore_vt).transpose();
        let reporting = self.restore_reporting(out, handoff);
        vt.and(reporting)?;
        // A failed mouse release can still replay cached VT flags on retry.
        if handoff.is_none() && !mouse_active {
            self.original_vt = None;
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "windows_input_session_tests.rs"]
mod tests;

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
