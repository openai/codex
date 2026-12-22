use std::fmt;
use std::future::Future;
use std::io;
use std::io::IsTerminal;
use std::io::Result;
use std::io::Stdout;
use std::io::Write;
use std::io::stdin;
use std::io::stdout;
use std::panic;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU32;
use std::sync::atomic::Ordering;
use std::time::Duration;

use crossterm::Command;
use crossterm::SynchronizedUpdate;
use crossterm::cursor::SetCursorStyle;
use crossterm::event::DisableBracketedPaste;
use crossterm::event::DisableFocusChange;
use crossterm::event::EnableBracketedPaste;
#[cfg(not(windows))]
use crossterm::event::EnableFocusChange;
use crossterm::event::KeyEvent;
use crossterm::event::MouseEvent;
use ratatui::backend::Backend;
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::disable_raw_mode;
use ratatui::crossterm::terminal::enable_raw_mode;
use ratatui::layout::Offset;
use ratatui::layout::Position;
use ratatui::layout::Rect;
use ratatui::layout::Size;
use ratatui::text::Line;
use tokio::sync::broadcast;
use tokio_stream::Stream;

pub use self::frame_requester::FrameRequester;
use self::input_boundary::TerminalInitializationGuard;
pub(crate) use self::input_boundary::discard_pending_terminal_input;
#[cfg(all(test, unix))]
use self::input_boundary::terminal_input_is_readable;
use crate::custom_terminal;
use crate::custom_terminal::Terminal as CustomTerminal;
use crate::insert_history::HistoryLineWrapPolicy;
use crate::insert_history::InsertHistoryMode;
use crate::notifications::DesktopNotificationBackend;
use crate::notifications::detect_backend;
use crate::terminal_capabilities;
use crate::terminal_capabilities::ScrollbackStrategy;
use crate::terminal_capabilities::keyboard_modes;
use crate::terminal_hyperlinks::HyperlinkLine;
use crate::terminal_hyperlinks::plain_hyperlink_lines;
use crate::tui::alternate_screen::ALTERNATE_SCREEN;
pub(super) use crate::tui::event_stream::EventBroker;
pub(crate) use crate::tui::event_stream::TerminalInput;
pub(crate) use crate::tui::event_stream::TuiEventStream;
#[cfg(unix)]
use crate::tui::job_control::SuspendContext;
use crate::tui::screen_size::ScreenSizePolicy;
use codex_config::types::NotificationCondition;
use codex_config::types::NotificationMethod;

mod alternate_screen;
mod event_stream;
mod frame_rate_limiter;
mod frame_requester;
pub(crate) mod image_cells;
mod input_boundary;
#[cfg(unix)]
mod job_control;
mod link_pointer;
#[cfg(unix)]
mod palette_source;
#[cfg(all(test, windows))]
#[path = "tui/windows_console_tests.rs"]
mod windows_console_tests;
pub(crate) use link_pointer::PointerShape;
#[cfg(test)]
#[path = "tui/inline_image_history_tests.rs"]
mod inline_image_history_tests;
mod notification_preview;
#[cfg(test)]
#[path = "tui/owned_screen_tests.rs"]
mod owned_screen_tests;
#[cfg(all(test, unix))]
#[path = "tui_panic_tests.rs"]
mod panic_tests;
mod screen_size;
mod scrollback;
mod selection_clipboard;
mod size_monitor;
#[cfg(all(test, unix))]
#[path = "tui_startup_tests.rs"]
mod startup_tests;
mod terminal_stderr;
#[cfg(test)]
pub(crate) mod test_support;
#[cfg(any(windows, test))]
mod windows_console;
#[cfg(windows)]
pub(crate) use windows_console::framed_paste_enabled;
#[cfg(any(windows, test))]
mod windows_key_sequence;

pub(crate) use selection_clipboard::SelectionCopy;

/// Target frame interval for UI redraw scheduling.
pub(crate) const TARGET_FRAME_INTERVAL: Duration = frame_rate_limiter::MIN_FRAME_INTERVAL;

/// A type alias for the terminal type used in this application
pub type Terminal = CustomTerminal<CrosstermBackend<Stdout>>;

pub(crate) struct InitializedTerminal {
    pub(crate) terminal: Terminal,
    pub(crate) enhanced_keys_supported: bool,
    pub(crate) prefer_inline_screen: bool,
    pub(crate) probed_kitty_graphics: Option<bool>,
    pub(crate) stderr_guard: terminal_stderr::TerminalStderrGuard,
}

pub(crate) fn reports_key_releases() -> bool {
    keyboard_modes::reports_key_releases()
}

pub(crate) fn mouse_capture_disabled() -> bool {
    ALTERNATE_SCREEN.is_active()
        && ALTERNATE_SCREEN.mouse_policy() == terminal_capabilities::MouseCapture::Disabled
}

fn should_emit_notification(condition: NotificationCondition, terminal_focused: bool) -> bool {
    match condition {
        NotificationCondition::Unfocused => !terminal_focused,
        NotificationCondition::Always => true,
    }
}

impl Drop for Tui {
    fn drop(&mut self) {
        if let Err(err) = self.clear_ambient_pet_image() {
            tracing::debug!(error = %err, "failed to clear ambient pet image on TUI drop");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use super::clear_for_viewport_change;
    use super::should_emit_notification;
    use crate::custom_terminal::Terminal as CustomTerminal;
    use crate::test_backend::VT100Backend;
    use codex_config::types::NotificationCondition;
    use ratatui::layout::Position;
    use ratatui::layout::Rect;
    use ratatui::text::Line;

    #[test]
    fn unfocused_notification_condition_is_suppressed_when_focused() {
        assert!(!should_emit_notification(
            NotificationCondition::Unfocused,
            /*terminal_focused*/ true
        ));
    }

    #[test]
    fn always_notification_condition_emits_when_focused() {
        assert!(should_emit_notification(
            NotificationCondition::Always,
            /*terminal_focused*/ true
        ));
    }

    #[test]
    fn windows_console_input_modes_preserve_original_vt_input_state() {
        let input_record_mode = super::windows_console::input_record_mode(/*mode*/ 0x398);
        assert_eq!(input_record_mode, 0x198);
        assert_eq!(
            super::windows_console::restored_input_mode(
                input_record_mode,
                super::windows_console::VirtualTerminalInput::Enabled,
            ),
            0x398
        );
        assert_eq!(
            super::windows_console::restored_input_mode(
                /*mode*/ 0x198,
                super::windows_console::VirtualTerminalInput::Disabled,
            ),
            0x198
        );
    }

    #[test]
    fn unfocused_notification_condition_emits_when_unfocused() {
        assert!(should_emit_notification(
            NotificationCondition::Unfocused,
            /*terminal_focused*/ false
        ));
    }

    #[test]
    fn first_viewport_change_clears_from_new_viewport_when_old_viewport_is_empty() {
        let width = 12;
        let height = 4;
        let backend = VT100Backend::new(width, height);
        let mut terminal =
            CustomTerminal::with_options_and_cursor_position(backend, Position { x: 0, y: 1 })
                .expect("terminal");
        write!(
            terminal.backend_mut(),
            "shell line\r\nstale cells\r\nmore stale"
        )
        .expect("prefill terminal");

        clear_for_viewport_change(
            &mut terminal,
            Rect::new(
                /*x*/ 0,
                /*y*/ 1,
                /*width*/ width,
                /*height*/ height - 1,
            ),
        )
        .expect("clear transition");

        let rows: Vec<String> = terminal
            .backend()
            .vt100()
            .screen()
            .rows(/*start*/ 0, width)
            .collect();
        assert!(
            rows[0].contains("shell line"),
            "expected content before the viewport to remain visible, rows: {rows:?}"
        );
        assert!(
            !rows.iter().skip(1).any(|row| row.contains("stale")),
            "expected stale cells inside the new viewport to be cleared, rows: {rows:?}"
        );
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn inserting_history_lines_schedules_a_draw() {
        let mut tui = crate::tui::test_support::make_test_tui().expect("test tui");
        let mut draw_rx = tui.draw_tx.subscribe();

        tui.insert_history_lines(vec![Line::from("committed stream line")]);
        tokio::time::advance(std::time::Duration::from_millis(20)).await;

        assert!(matches!(
            tokio::time::timeout(std::time::Duration::from_millis(50), draw_rx.recv()).await,
            Ok(Ok(()))
        ));
    }
}

fn set_modes() -> Result<terminal_capabilities::SessionCapabilities> {
    ensure_virtual_terminal_processing()?;

    execute!(stdout(), EnableBracketedPaste)?;

    enable_raw_mode()?;
    #[cfg(windows)]
    windows_console::set_input_record_mode()?;
    // Enable keyboard enhancement flags so modifiers for keys like Enter are disambiguated.
    // chat_composer.rs is using a keyboard event listener to enter for any modified keys
    // to create a new line that require this.
    // Some terminals (notably legacy Windows consoles) do not support
    // keyboard enhancement flags. Attempt to enable them, but continue
    // gracefully if unsupported.
    let options = keyboard_modes::enable_keyboard_enhancement(&mut stdout());

    #[cfg(not(windows))]
    let _ = execute!(stdout(), EnableFocusChange);
    #[cfg(windows)]
    let _ = execute!(stdout(), DisableFocusChange);
    Ok(options)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct EnableAlternateScroll;

impl Command for EnableAlternateScroll {
    fn write_ansi(&self, f: &mut impl fmt::Write) -> fmt::Result {
        write!(f, "\x1b[?1007h")
    }

    #[cfg(windows)]
    fn execute_winapi(&self) -> Result<()> {
        Err(std::io::Error::other(
            "tried to execute EnableAlternateScroll using WinAPI; use ANSI instead",
        ))
    }

    #[cfg(windows)]
    fn is_ansi_code_supported(&self) -> bool {
        true
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DisableAlternateScroll;

impl Command for DisableAlternateScroll {
    fn write_ansi(&self, f: &mut impl fmt::Write) -> fmt::Result {
        write!(f, "\x1b[?1007l")
    }

    #[cfg(windows)]
    fn execute_winapi(&self) -> Result<()> {
        Err(std::io::Error::other(
            "tried to execute DisableAlternateScroll using WinAPI; use ANSI instead",
        ))
    }

    #[cfg(windows)]
    fn is_ansi_code_supported(&self) -> bool {
        true
    }
}

#[derive(Clone, Copy)]
enum RawModeRestore<'a> {
    DrainAndDisable(&'a EventBroker),
    Disable,
    Keep,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyboardRestore {
    PopStack,
    ResetAfterExit,
}

#[derive(Clone, Copy)]
pub(crate) enum TerminalHandoff {
    Restore,
    KeepScreen,
    /// Restore the screen and discard trailing picker input before returning to the draft.
    Picker,
}

fn restore_common(
    raw_mode_restore: RawModeRestore<'_>,
    keyboard_restore: KeyboardRestore,
    handoff: TerminalHandoff,
) -> Result<()> {
    let mut first_error = ensure_virtual_terminal_processing().err();
    #[cfg(unix)]
    let mouse_was_active = ALTERNATE_SCREEN.is_mouse_active();

    let screen_result = match handoff {
        TerminalHandoff::KeepScreen if ALTERNATE_SCREEN.is_active() => {
            let result = ALTERNATE_SCREEN.release_input(&mut stdout());
            let _ = execute!(stdout(), keyboard_modes::DisableModifyOtherKeys);
            result
        }
        TerminalHandoff::Restore | TerminalHandoff::KeepScreen | TerminalHandoff::Picker => {
            ALTERNATE_SCREEN.restore(&mut stdout(), keyboard_restore)
        }
    };
    if let Err(err) = screen_result {
        first_error.get_or_insert(err);
    }

    if let Err(err) = execute!(stdout(), DisableBracketedPaste) {
        first_error.get_or_insert(err);
    }
    let _ = execute!(stdout(), DisableFocusChange);
    if let RawModeRestore::DrainAndDisable(_events) = raw_mode_restore {
        #[cfg(unix)]
        if let Err(err) = _events.wait_for_exit_reports(mouse_was_active) {
            tracing::debug!(%err, "failed to drain outstanding terminal reports");
        }
        flush_terminal_input_buffer();
    }
    if !matches!(raw_mode_restore, RawModeRestore::Keep)
        && let Err(err) = disable_raw_mode()
    {
        first_error.get_or_insert(err);
    }
    let mut out = stdout().lock();
    if custom_terminal::STDOUT_CURSOR_STYLED.load(Ordering::Relaxed)
        && let Err(err) = crossterm::queue!(out, SetCursorStyle::DefaultUserShape)
    {
        first_error.get_or_insert(err);
    }
    if let Err(err) = execute!(out, crossterm::cursor::Show) {
        first_error.get_or_insert(err);
    }
    match first_error {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

/// Restore the terminal to its original state.
/// Inverse of `set_modes`.
#[cfg(unix)]
pub fn restore() -> Result<()> {
    restore_common(
        RawModeRestore::Disable,
        KeyboardRestore::PopStack,
        TerminalHandoff::Restore,
    )
}

/// Force crossterm's cached raw-mode state back in sync with the terminal after `fg`.
///
/// A shell may restore the job's saved termios after the process receives `SIGCONT`. When that
/// races with [`set_modes`], crossterm still believes raw mode is enabled even though the terminal
/// has returned to canonical, echoing mode. Clearing crossterm's saved state before enabling raw
/// mode again makes the kernel state authoritative once the shell has completed its handoff.
#[cfg(unix)]
pub(super) fn reapply_raw_mode_after_resume() -> Result<()> {
    disable_raw_mode()?;
    enable_raw_mode()
}

/// Restore the terminal after Codex is exiting.
///
/// Uses a stronger keyboard reset than `restore` so the parent shell recovers even if a
/// terminal missed the stack pop that normally pairs with [`set_modes`].
pub fn restore_after_exit() -> Result<()> {
    restore_after_exit_with_events(/*events*/ None)
}

/// Discard reports and interleaved keystrokes before handing the terminal back to the shell.
pub(super) fn restore_after_exit_with_events(events: Option<&EventBroker>) -> Result<()> {
    let raw_mode_restore = match events {
        Some(_) if std::thread::panicking() => {
            // The panic hook restored terminal modes. Flush queued reports without locking the reader.
            flush_terminal_input_buffer();
            RawModeRestore::Disable
        }
        Some(events) => {
            events.pause_events();
            RawModeRestore::DrainAndDisable(events)
        }
        None => RawModeRestore::Disable,
    };
    let mut first_error = restore_common(
        raw_mode_restore,
        KeyboardRestore::ResetAfterExit,
        TerminalHandoff::Restore,
    )
    .err();
    #[cfg(windows)]
    if let Err(err) = windows_console::restore_input_mode(/*handoff*/ None) {
        first_error.get_or_insert(err);
    }
    if let Err(err) = terminal_stderr::finish() {
        first_error.get_or_insert(err);
    }
    if let Err(err) = crate::terminal_program_status::clear_terminal_program_status() {
        first_error.get_or_insert(err);
    }

    match first_error {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

/// Restore the terminal to its original state, but keep raw mode enabled.
fn restore_keep_raw(handoff: TerminalHandoff) -> Result<()> {
    restore_common(RawModeRestore::Keep, KeyboardRestore::PopStack, handoff)
}

/// Flush the underlying stdin buffer to clear any input that may be buffered at the terminal level.
/// For example, clears any user input that occurred while the crossterm EventStream was dropped.
#[cfg(unix)]
fn flush_terminal_input_buffer() {
    // Safety: flushing the stdin queue is safe and does not move ownership.
    let result = unsafe { libc::tcflush(libc::STDIN_FILENO, libc::TCIFLUSH) };
    if result != 0 {
        let err = std::io::Error::last_os_error();
        tracing::warn!("failed to tcflush stdin: {err}");
    }
}

/// Flush the underlying stdin buffer to clear any input that may be buffered at the terminal level.
/// For example, clears any user input that occurred while the crossterm EventStream was dropped.
#[cfg(windows)]
fn flush_terminal_input_buffer() {
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Console::FlushConsoleInputBuffer;
    use windows_sys::Win32::System::Console::GetStdHandle;
    use windows_sys::Win32::System::Console::STD_INPUT_HANDLE;

    let handle = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
    if handle == INVALID_HANDLE_VALUE || handle.is_null() {
        let err = unsafe { GetLastError() };
        tracing::warn!("failed to get stdin handle for flush: error {err}");
        return;
    }

    let result = unsafe { FlushConsoleInputBuffer(handle) };
    if result == 0 {
        let err = unsafe { GetLastError() };
        tracing::warn!("failed to flush stdin buffer: error {err}");
    }
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn flush_terminal_input_buffer() {}

/// Initialize the terminal (inline viewport; history stays in normal scrollback)
pub(crate) fn init() -> Result<InitializedTerminal> {
    if !stdin().is_terminal() {
        return Err(std::io::Error::other("stdin is not a terminal"));
    }
    if !stdout().is_terminal() {
        return Err(std::io::Error::other("stdout is not a terminal"));
    }
    custom_terminal::STDOUT_CURSOR_STYLED.store(false, Ordering::Relaxed);
    let mut restore_guard = TerminalInitializationGuard { active: true };
    let session = set_modes()?;

    set_panic_hook();

    #[cfg(windows)]
    windows_console::negotiate_framed_paste();

    #[cfg(unix)]
    let backend = CrosstermBackend::new(stdout());

    #[cfg(unix)]
    let probe_kitty_graphics = terminal_capabilities::should_probe_kitty_graphics();

    #[cfg(unix)]
    let startup_probe = {
        use crate::terminal_probe::StartupKeyboardEnhancementProbe;

        let started_at = std::time::Instant::now();
        let keyboard_probe = if keyboard_modes::keyboard_enhancement_disabled() {
            StartupKeyboardEnhancementProbe::Skip
        } else {
            StartupKeyboardEnhancementProbe::Query
        };
        match crate::terminal_probe::startup(
            crate::terminal_probe::DEFAULT_TIMEOUT,
            keyboard_probe,
            probe_kitty_graphics,
        ) {
            Ok(probe) => {
                tracing::info!(
                    duration_ms = %started_at.elapsed().as_millis(),
                    cursor_position = probe.cursor_position.is_some(),
                    default_colors = probe.default_colors.is_some(),
                    keyboard_enhancement_supported = ?probe.keyboard_enhancement_supported,
                    "terminal startup probes completed"
                );
                probe
            }
            Err(err) => {
                tracing::warn!(
                    duration_ms = %started_at.elapsed().as_millis(),
                    "terminal startup probes failed: {err}"
                );
                crate::terminal_probe::StartupProbe::default()
            }
        }
    };

    #[cfg(unix)]
    ALTERNATE_SCREEN.initial_scroll_enabled.store(
        startup_probe
            .alternate_scroll_enabled
            .unwrap_or(/*default*/ false),
        Ordering::Relaxed,
    );

    #[cfg(unix)]
    crate::terminal_palette::set_default_colors(startup_probe.default_colors);

    #[cfg(unix)]
    let cursor_pos = match startup_probe.cursor_position {
        Some(pos) => pos,
        None => {
            tracing::warn!("initial cursor position probe timed out; defaulting to origin");
            Position { x: 0, y: 0 }
        }
    };

    #[cfg(unix)]
    let enhanced_keys_supported = startup_probe
        .keyboard_enhancement_supported
        .unwrap_or(/*default*/ false);

    #[cfg(not(unix))]
    let mut backend = CrosstermBackend::new(stdout());

    #[cfg(not(unix))]
    let cursor_pos = cursor_position_with_crossterm(&mut backend);

    #[cfg(not(unix))]
    let enhanced_keys_supported = keyboard_modes::detect_keyboard_enhancement_supported();

    #[cfg(windows)]
    // OSC replies can arrive after their deadline. Defer OSC color queries until directory
    // trust and other protected startup screens have finished accepting their security decisions.
    crate::terminal_palette::set_default_colors(/*colors*/ None);

    let mut tui = CustomTerminal::with_options_and_cursor_position(backend, cursor_pos)?;
    #[cfg(unix)]
    let implicit_bidi = startup_probe.implicit_bidi;
    #[cfg(not(unix))]
    let implicit_bidi = None;
    tui.bidi_layout = terminal_capabilities::needs_bidi_layout(implicit_bidi);
    tui.ambiguous_width = terminal_capabilities::ambiguous_width();
    tui.virtual_image_base = session.virtual_image_base();
    let stderr_guard = terminal_stderr::TerminalStderrGuard::install()?;
    let initialized_terminal = InitializedTerminal {
        terminal: tui,
        enhanced_keys_supported,
        #[cfg(unix)]
        prefer_inline_screen: startup_probe
            .prefer_inline_screen
            .unwrap_or(/*default*/ false),
        #[cfg(not(unix))]
        prefer_inline_screen: false,
        #[cfg(unix)]
        probed_kitty_graphics: probe_kitty_graphics.then_some(startup_probe.kitty_graphics),
        #[cfg(not(unix))]
        probed_kitty_graphics: None,
        stderr_guard,
    };
    restore_guard.active = false;
    Ok(initialized_terminal)
}

#[cfg(not(unix))]
fn cursor_position_with_crossterm(backend: &mut CrosstermBackend<Stdout>) -> Position {
    backend.get_cursor_position().unwrap_or_else(|err| {
        tracing::warn!("failed to read initial cursor position; defaulting to origin: {err}");
        Position { x: 0, y: 0 }
    })
}

#[cfg(windows)]
fn probe_windows_default_colors() {
    let started_at = std::time::Instant::now();
    match crate::terminal_probe::default_colors(crate::terminal_probe::DEFAULT_TIMEOUT) {
        Ok(colors) => {
            tracing::info!(
                duration_ms = %started_at.elapsed().as_millis(),
                default_colors = colors.is_some(),
                "terminal default color probe completed"
            );
            crate::terminal_palette::set_default_colors(colors);
        }
        Err(err) => {
            tracing::warn!(
                duration_ms = %started_at.elapsed().as_millis(),
                "terminal default color probe failed: {err}"
            );
            crate::terminal_palette::set_default_colors(/*colors*/ None);
        }
    }
}

fn set_panic_hook() {
    let hook = panic::take_hook();
    panic::set_hook(Box::new(move |panic_info| {
        let _ = restore_after_exit(); // ignore any errors as we are already failing
        hook(panic_info);
    }));
}

#[derive(Clone, Debug)]
pub enum TuiEvent {
    /// A terminal key event after focus, paste, and protocol bookkeeping has been handled.
    Key(KeyEvent),
    /// A bracketed paste payload normalized by the app layer before it reaches the composer.
    Paste(String),
    /// A terminal mouse event for pointer interactions.
    Mouse(MouseEvent),
    /// A terminal size notification and its reported dimensions.
    ///
    /// Resize is separate from `Draw` so the app can run feature-gated pre-render logic without
    /// changing the default draw path for scheduled frames.
    Resize(Size),
    /// A scheduled repaint that does not necessarily correspond to a terminal size change.
    Draw,
    /// The first repaint after returning from process suspension.
    ///
    /// The app refreshes terminal geometry for this draw because resize events are not delivered
    /// while the process is suspended.
    Resume,
    /// A terminal focus notification indicating that the terminal or tab became active.
    FocusGained,
    /// A terminal focus notification indicating that the terminal or tab became inactive.
    FocusLost,
}

/// Controls whether the TUI requests mouse events from the terminal.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum MouseCapture {
    #[default]
    /// Follow the session default: capture only when the TUI owns the screen.
    Inherit,
    Enabled,
    /// Let the terminal handle gestures, including selection and opening links.
    Disabled,
}

impl MouseCapture {
    fn captures_mouse(self, owned_screen: bool) -> bool {
        match self {
            Self::Inherit => owned_screen,
            Self::Enabled => true,
            Self::Disabled => false,
        }
    }
}

// Zero denotes scrollback mode or a pane without Kitty passthrough.
static FULLSCREEN_VIRTUAL_IMAGE_BASE: AtomicU32 = AtomicU32::new(0);

pub(crate) fn fullscreen_virtual_image_base() -> Option<u32> {
    std::num::NonZeroU32::new(FULLSCREEN_VIRTUAL_IMAGE_BASE.load(Ordering::Relaxed))
        .map(std::num::NonZeroU32::get)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DeferredClear {
    ThreadSwitch,
    Replay,
}

pub struct Tui {
    pub(crate) terminal_resume: Option<Box<crate::terminal_resume::Reporter>>,
    pub(crate) link_hover: link_pointer::LinkHover,
    frame_requester: FrameRequester,
    shortcut_hud: Option<crate::bottom_pane::ShortcutHud>,
    pub(crate) shortcut_hud_area: Option<Rect>,
    draw_tx: broadcast::Sender<()>,
    pub(super) event_broker: Arc<EventBroker>,
    pub(crate) terminal_size_tags: crate::terminal_size_telemetry::LaunchTags,
    pub(crate) terminal: Terminal,
    pending_history_lines: Vec<PendingHistoryLines>,
    clear_on_draw: Option<DeferredClear>,
    screen_size: ScreenSizePolicy,
    ambient_pet_image_state: crate::pets::PetImageRenderState,
    pet_picker_preview_image_state: crate::pets::PetImageRenderState,
    pub(crate) retained_images: Vec<crate::transcript_image::ImagePlacement>,
    alt_saved_viewport: Option<ratatui::layout::Rect>,
    #[cfg(unix)]
    pub(crate) suspend_context: SuspendContext,
    // True when an overlay or the owned transcript uses the alternate screen.
    alt_screen_active: Arc<AtomicBool>,
    // True when terminal/tab is focused; updated internally from crossterm events
    terminal_focused: Arc<AtomicBool>,
    enhanced_keys_supported: bool,
    // The current screen's keyboard stack entry can opt into standalone modifier events.
    shortcut_guide_reports_modifier_keys: bool,
    // Cache the startup result so later configuration loads use the same terminal policy.
    pub(crate) prefer_inline_screen: bool,
    pub(crate) probed_kitty_graphics: Option<bool>,
    notification_backend: Option<DesktopNotificationBackend>,
    notification_condition: NotificationCondition,
    scrollback: ScrollbackStrategy,
    // When false, overlays stay on the inline screen.
    alt_screen_enabled: bool,
    // Keep the alternate screen alive when an overlay closes.
    owned_screen: bool,
    pub(crate) mouse_capture: MouseCapture,
    // Copies and native ownership survive closing an overlay or startup picker.
    primary_selection: Arc<AtomicBool>,
    pub(crate) clipboard: crate::clipboard_copy::worker::ClipboardWorker,
    /// A timed-out OS request holds its slot until the native call actually returns.
    pub(crate) desktop_worker: std::sync::Arc<tokio::sync::Semaphore>,
    // Keeps unmanaged process stderr writes out of the inline viewport.
    _stderr_guard: terminal_stderr::TerminalStderrGuard,
}

struct PendingHistoryLines {
    lines: Vec<HyperlinkLine>,
    wrap_policy: HistoryLineWrapPolicy,
    finalized_stream: bool,
}

fn clear_for_viewport_change<B>(terminal: &mut CustomTerminal<B>, new_area: Rect) -> Result<()>
where
    B: Backend<Error = io::Error> + Write,
{
    let clear_position = if terminal.viewport_area.is_empty() {
        new_area.as_position()
    } else {
        terminal.viewport_area.as_position()
    };
    terminal.clear_after_position(clear_position)
}

impl Tui {
    #[cfg(test)]
    pub(crate) fn pending_history_lines_for_test(&self) -> Vec<HyperlinkLine> {
        self.pending_history_lines
            .iter()
            .flat_map(|batch| batch.lines.iter().cloned())
            .collect()
    }

    pub(crate) fn is_alt_screen_enabled(&self) -> bool {
        self.alt_screen_enabled
    }

    pub(crate) fn new(
        mut terminal: Terminal,
        enhanced_keys_supported: bool,
        stderr_guard: terminal_stderr::TerminalStderrGuard,
    ) -> Self {
        terminal.uses_stdout = true;
        let (draw_tx, _) = broadcast::channel(1);
        let frame_requester = FrameRequester::new(draw_tx.clone());

        // Cache this to avoid contention with the event reader.
        terminal_capabilities::stdout_color_level();
        let _ = crate::terminal_palette::default_colors();
        let (scrollback, poll_session) = terminal_capabilities::screen_capabilities();
        let mut event_broker = EventBroker::new();
        event_broker.size_monitor = size_monitor::SizeMonitor::start(
            poll_session,
            terminal.last_known_screen_size,
            draw_tx.clone(),
        );

        Self {
            terminal_resume: None,
            link_hover: link_pointer::LinkHover::default(),
            frame_requester,
            shortcut_hud: None,
            shortcut_hud_area: None,
            draw_tx,
            event_broker: Arc::new(event_broker),
            terminal_size_tags: Default::default(),
            terminal,
            pending_history_lines: vec![],
            clear_on_draw: None,
            screen_size: ScreenSizePolicy::default(),
            ambient_pet_image_state: crate::pets::PetImageRenderState::default(),
            pet_picker_preview_image_state: crate::pets::PetImageRenderState::default(),
            retained_images: Vec::new(),
            alt_saved_viewport: None,
            #[cfg(unix)]
            suspend_context: SuspendContext::new(),
            alt_screen_active: Arc::new(AtomicBool::new(false)),
            terminal_focused: Arc::new(AtomicBool::new(true)),
            enhanced_keys_supported,
            shortcut_guide_reports_modifier_keys: false,
            prefer_inline_screen: false,
            probed_kitty_graphics: None,
            notification_backend: Some(detect_backend(NotificationMethod::default())),
            notification_condition: NotificationCondition::default(),
            scrollback,
            alt_screen_enabled: true,
            owned_screen: false,
            mouse_capture: MouseCapture::Inherit,
            primary_selection: terminal_capabilities::detect_primary_selection(),
            clipboard: Default::default(),
            desktop_worker: std::sync::Arc::new(tokio::sync::Semaphore::new(1)),
            _stderr_guard: stderr_guard,
        }
    }

    /// Set whether overlays switch to the alternate screen or stay inline.
    pub fn set_alt_screen_enabled(&mut self, enabled: bool) {
        if !enabled && self.owned_screen {
            let _ = self.set_owned_screen(/*owned*/ false);
        }
        self.alt_screen_enabled = enabled;
    }

    fn record_owned_screen(&mut self, owned: bool) {
        self.owned_screen = owned;
        FULLSCREEN_VIRTUAL_IMAGE_BASE.store(
            if owned {
                self.terminal.virtual_image_base.unwrap_or_default()
            } else {
                0
            },
            Ordering::Relaxed,
        );
    }

    /// Defer a fresh fullscreen launch until its first synchronized frame is ready.
    pub(crate) fn prepare_owned_screen(&mut self, owned: bool) -> Result<()> {
        if owned && self.alt_screen_enabled && !self.is_alt_screen_active() {
            self.record_owned_screen(/*owned*/ true);
            self.frame_requester.schedule_frame();
            Ok(())
        } else {
            self.set_owned_screen(owned)
        }
    }

    /// Own the terminal for the session, unless alternate-screen rendering is disabled.
    ///
    /// Closing an overlay retains the screen; external programs and suspension temporarily
    /// restore the shell. Startup resolves ownership before the conversation begins.
    pub fn set_owned_screen(&mut self, owned: bool) -> Result<()> {
        let owned = owned && self.alt_screen_enabled;
        if self.owned_screen == owned {
            return Ok(());
        }
        let transition = if owned {
            self.owned_screen = true;
            if self.is_alt_screen_active() {
                ALTERNATE_SCREEN
                    .configure_input(self.terminal.backend_mut(), /*capture_mouse*/ true)
            } else {
                self.enter_alt_screen()
            }
        } else {
            self.leave_alt_screen_for_handoff()
        };
        if let Err(error) = transition {
            self.record_owned_screen(self.is_alt_screen_active());
            self.terminal.invalidate_viewport();
            return Err(error);
        }
        self.record_owned_screen(owned);
        self.frame_requester.schedule_frame();
        Ok(())
    }

    /// Whether the session owns the screen, including while temporarily yielding to an editor.
    pub fn is_owned_screen(&self) -> bool {
        self.transcript_mode().is_owned()
    }

    pub(crate) fn transcript_mode(&self) -> crate::transcript_mode::TranscriptMode {
        crate::transcript_mode::TranscriptMode::resolve(self.owned_screen, self.alt_screen_enabled)
    }

    pub(crate) fn primary_selection_available(&self) -> bool {
        self.primary_selection.load(Ordering::Relaxed)
    }

    /// Retain the mouse capture policy across temporary editor, suspend and panic handoffs.
    /// Actual terminal capture is tracked by AlternateScreen so partial writes remain cleanable.
    pub(crate) fn set_mouse_capture(&mut self, mouse_capture: MouseCapture) -> Result<()> {
        if self.alt_screen_enabled && self.is_alt_screen_active() {
            self.mouse_capture.apply(
                &ALTERNATE_SCREEN,
                self.terminal.backend_mut(),
                mouse_capture,
                self.owned_screen,
            )
        } else {
            self.mouse_capture = mouse_capture;
            Ok(())
        }
    }

    // Nested screens such as /resume retain the capture request across draws.
    // Apply a new mouse policy even if the screen never changes its request.
    fn refresh_mouse_policy(&mut self) -> Result<()> {
        if ALTERNATE_SCREEN.is_active()
            && let Some(mouse) = self
                .event_broker
                .size_monitor
                .as_ref()
                .and_then(size_monitor::SizeMonitor::mouse)
        {
            // Selection ticks can run before this draw applies the policy. Give
            // even a stationary drag a chance to end without a button release.
            if mouse == terminal_capabilities::MouseCapture::Disabled
                && mouse != ALTERNATE_SCREEN.mouse_policy()
            {
                self.frame_requester.schedule_frame();
            }
            ALTERNATE_SCREEN.set_mouse_policy(mouse);
            self.set_mouse_capture(self.mouse_capture)?;
        }
        Ok(())
    }

    pub fn set_notification_settings(
        &mut self,
        method: NotificationMethod,
        condition: NotificationCondition,
    ) {
        self.notification_backend = Some(detect_backend(method));
        self.notification_condition = condition;
    }

    pub(crate) fn set_notification_condition(&mut self, condition: NotificationCondition) {
        self.notification_condition = condition;
    }

    pub(crate) fn is_terminal_focused(&self) -> bool {
        self.terminal_focused.load(Ordering::Relaxed)
    }

    pub fn frame_requester(&self) -> FrameRequester {
        self.frame_requester.clone()
    }

    pub fn enhanced_keys_supported(&self) -> bool {
        self.enhanced_keys_supported
    }

    pub(crate) fn set_shortcut_guide_keyboard_mode(&mut self, enabled: bool) {
        let enabled = enabled
            && keyboard_modes::supports_modifier_key_reporting(self.enhanced_keys_supported);
        if enabled == self.shortcut_guide_reports_modifier_keys {
            return;
        }
        let result =
            keyboard_modes::set_modifier_key_reporting(self.terminal.backend_mut(), enabled);
        // A partial enable write can still take effect. Remember to send the disable.
        if enabled || result.is_ok() {
            self.shortcut_guide_reports_modifier_keys = enabled;
        }
    }

    pub fn is_alt_screen_active(&self) -> bool {
        self.alt_screen_active.load(Ordering::Relaxed)
    }

    // Drop crossterm EventStream to avoid stdin conflicts with other processes.
    pub fn pause_events(&mut self) {
        self.link_hover.mouse = None;
        self.event_broker.pause_events();
    }

    // Resume crossterm EventStream to resume stdin polling.
    // Inverse of `pause_events`.
    pub fn resume_events(&mut self) {
        self.event_broker.resume_events();
    }

    /// Defer interactive color queries until protected startup decisions have completed.
    pub(crate) fn probe_default_colors_after_protected_startup(&mut self) {
        // A legacy Escape key can look like the start of a delayed OSC reply.
        #[cfg(unix)]
        if self.enhanced_keys_supported
            && crate::terminal_probe::da1_supported()
            && let Some(mode) = terminal_capabilities::live_palette()
        {
            self.event_broker
                .enable_palette_source(self.frame_requester(), mode);
        }
        #[cfg(windows)]
        {
            self.pause_events();
            probe_windows_default_colors();
            self.resume_events();
            self.frame_requester.schedule_frame();
        }
    }

    /// Reclaim terminal modes and stderr after a panic hook ran inside a recovery boundary.
    pub(crate) fn recover_after_caught_panic(&mut self) -> Result<()> {
        set_modes()?;
        let restore_modifier_reporting =
            std::mem::take(&mut self.shortcut_guide_reports_modifier_keys);
        #[cfg(windows)]
        {
            self.pause_events();
            windows_console::negotiate_framed_paste();
            self.resume_events();
        }
        self._stderr_guard.recover_after_caught_panic()?;
        self.terminal.invalidate_cursor_state();
        if self.is_owned_screen() || self.mouse_capture != MouseCapture::Inherit {
            let saved = self.alt_saved_viewport;
            self.alt_screen_active
                .store(/*val*/ false, Ordering::Relaxed);
            if let Some(saved) = saved {
                // The panic hook returned to the main screen; clear only its inline viewport.
                self.terminal.set_viewport_area(saved);
            }
            self.terminal.hide_cursor()?;
            self.enter_alt_screen()?;
            self.alt_saved_viewport = saved.or(self.alt_saved_viewport);
        }
        self.set_shortcut_guide_keyboard_mode(restore_modifier_reporting);
        self.terminal.invalidate_viewport();
        self.frame_requester().schedule_frame();
        Ok(())
    }

    /// Discard buffered typeahead before an interactive screen that can confirm an action.
    ///
    /// Earlier work can leave parsed key events in crossterm's queue and additional bytes in the
    /// terminal input buffer. Neither should activate the next screen before the user has seen it.
    /// Pause the event stream and drain all input through crossterm so incomplete bracketed paste
    /// remains safely framed.
    pub(crate) fn discard_pending_input_before_interactive_screen(&mut self) -> Result<()> {
        self.link_hover.mouse = None;
        self.event_broker.pause_for_input_drain();
        let drain_result = discard_pending_terminal_input();
        self.resume_events();
        drain_result
    }

    /// Keep terminal events paused between batches. The caller retries before showing
    /// the restored composer or allowing fresh input.
    pub(crate) fn discard_pending_input_after_thread_transition(&mut self) -> std::task::Poll<()> {
        self.link_hover.mouse = None;
        self.event_broker.pause_for_input_drain();
        let result = self.event_broker.drain_transition_input();
        if let Err(err) = result {
            if err.kind() == std::io::ErrorKind::TimedOut {
                return std::task::Poll::Pending;
            }
            tracing::warn!(%err, "failed to discard input after thread transition");
        }
        self.resume_events();
        // Any batch can consume a resize. Sample geometry after the final one.
        self.schedule_screen_size_recheck(Duration::ZERO);
        std::task::Poll::Ready(())
    }

    /// Temporarily restore terminal state to run an external interactive program `f`.
    ///
    /// This pauses crossterm's stdin polling by dropping the underlying event stream, restores
    /// terminal modes and stderr while keeping raw mode enabled, then re-applies Codex TUI modes
    /// and stderr suppression before resuming events.
    pub(crate) async fn with_restored<R, E, F, Fut>(
        &mut self,
        handoff: TerminalHandoff,
        f: F,
    ) -> std::result::Result<R, E>
    where
        E: From<std::io::Error>,
        F: FnOnce() -> Fut,
        Fut: Future<Output = std::result::Result<R, E>>,
    {
        self.pause_for_handoff(handoff)?;
        self.run_with_paused_input(handoff, f).await
    }

    /// On failure the current screen retains input and can process another batch.
    pub(crate) fn pause_for_handoff(&mut self, _handoff: TerminalHandoff) -> io::Result<()> {
        #[cfg(windows)]
        if matches!(_handoff, TerminalHandoff::Picker)
            && self.event_broker.has_pending_windows_input()
        {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        self.link_hover.mouse = None;
        if let Err(err) = self.event_broker.pause_for_handoff(
            #[cfg(windows)]
            _handoff,
        ) {
            self.resume_events();
            return Err(err);
        }
        Ok(())
    }

    /// Run the operation once after `pause_for_handoff` succeeds, then resume the input stream.
    pub(crate) async fn run_with_paused_input<R, E, Fut>(
        &mut self,
        handoff: TerminalHandoff,
        f: impl FnOnce() -> Fut,
    ) -> std::result::Result<R, E>
    where
        E: From<io::Error>,
        Fut: Future<Output = std::result::Result<R, E>>,
    {
        let restore_modifier_reporting = self.shortcut_guide_reports_modifier_keys;
        self.set_shortcut_guide_keyboard_mode(/*enabled*/ false);

        // Restore both screens' input modes before giving the terminal to an editor. Repaint the
        // last frame on the alternate screen so separate-window editors leave Codex visible.
        let was_alt_screen = self.is_alt_screen_active();
        if let Err(err) = self.terminal.clear_frame_images(&mut self.retained_images) {
            tracing::warn!(%err, "failed to clear images before terminal handoff");
        }
        let visible_frame = (was_alt_screen && matches!(handoff, TerminalHandoff::KeepScreen))
            .then(|| self.terminal.previous_buffer().clone());
        let restore_result = if let Some(visible_frame) = visible_frame {
            stdout()
                .sync_update(|_| {
                    let leave_result = self.leave_alt_screen_for_handoff();
                    let main_result = restore_keep_raw(TerminalHandoff::Restore);
                    let enter_result = self.enter_alt_screen();
                    if !self.is_alt_screen_active() {
                        return leave_result.and(main_result).and(enter_result);
                    }
                    let draw_result = if enter_result.is_ok() {
                        self.terminal.draw(|frame| {
                            let area = frame.area().intersection(visible_frame.area);
                            for y in area.top()..area.bottom() {
                                for x in area.left()..area.right() {
                                    frame.buffer_mut()[(x, y)] = visible_frame[(x, y)].clone();
                                }
                            }
                        })
                    } else {
                        Ok(())
                    };
                    let input_result = restore_keep_raw(TerminalHandoff::KeepScreen);
                    leave_result
                        .and(main_result)
                        .and(enter_result)
                        .and(draw_result)
                        .and(input_result)
                })
                .and_then(std::convert::identity)
        } else {
            if was_alt_screen {
                let _ = self.leave_alt_screen_for_handoff();
            }
            restore_keep_raw(TerminalHandoff::Restore)
        };
        // Both screens share console input on Windows. Restore it once
        // after the last screen transition, which can itself change the input mode.
        #[cfg(windows)]
        if let Err(err) = windows_console::restore_input_mode(Some(handoff)) {
            tracing::warn!(%err, "failed to restore Windows console input");
        }
        if let Err(err) = restore_result {
            tracing::warn!("failed to restore terminal modes before external program: {err}");
        }
        if let Err(err) = terminal_stderr::pause() {
            tracing::warn!("failed to restore terminal stderr before external program: {err}");
        }
        if let Err(err) = crate::terminal_program_status::clear_terminal_program_status() {
            tracing::debug!(error = %err, "failed to clear terminal program status before external program");
        }

        let output = f().await;

        if was_alt_screen && matches!(handoff, TerminalHandoff::KeepScreen) {
            // The editor may already have left the alternate screen. Return to the main screen
            // before reapplying its keyboard mode and entering the alternate screen again.
            let _ = self.leave_alt_screen_for_handoff();
        }

        if let Err(err) = terminal_stderr::resume() {
            tracing::warn!("failed to suppress terminal stderr after external program: {err}");
        }
        // An editor's suspend/resume cycle can change termios behind crossterm's raw-mode cache.
        // Clear that cache so set_modes actually restores raw mode.
        #[cfg(unix)]
        if let Err(err) = disable_raw_mode() {
            tracing::warn!("failed to reset raw mode after external program: {err}");
        }
        if let Err(err) = set_modes() {
            tracing::warn!("failed to re-enable terminal modes after external program: {err}");
        } else {
            self.shortcut_guide_reports_modifier_keys = false;
        }
        self.terminal.invalidate_cursor_state();
        // After the external program `f` finishes, reset terminal state and flush any buffered keypresses.
        flush_terminal_input_buffer();
        #[cfg(windows)]
        windows_console::negotiate_framed_paste();

        if was_alt_screen {
            let _ = self.enter_alt_screen();
        }
        self.set_shortcut_guide_keyboard_mode(restore_modifier_reporting);

        crate::terminal_program_status::invalidate_terminal_program_status();
        if let Some(resume) = &mut self.terminal_resume {
            resume.invalidate();
        }
        if matches!(handoff, TerminalHandoff::Picker) {
            // Re-enabling Windows input reporting can queue a second Enter.
            // Drain after the mode replies, while the draft still owns no input.
            self.discard_pending_input_before_interactive_screen()?;
        } else {
            self.resume_events();
        }
        self.schedule_screen_size_recheck(Duration::ZERO);
        output
    }

    /// Emit a desktop notification now if the terminal is unfocused.
    /// Returns true if a notification was posted.
    pub fn notify(&mut self, message: impl AsRef<str>) -> bool {
        let terminal_focused = self.is_terminal_focused();
        if !should_emit_notification(self.notification_condition, terminal_focused) {
            return false;
        }

        let Some(backend) = self.notification_backend.as_mut() else {
            return false;
        };

        let message = message.as_ref().to_string();
        match backend.notify(&message) {
            Ok(()) => true,
            Err(err) => {
                let method = backend.method();
                tracing::warn!(
                    error = %err,
                    method = %method,
                    "Failed to emit terminal notification; disabling future notifications"
                );
                self.notification_backend = None;
                false
            }
        }
    }

    pub fn event_stream(&self) -> Pin<Box<dyn Stream<Item = TuiEvent> + Send + 'static>> {
        Box::pin(self.input_stream())
    }

    /// Standalone prompts have fixed shortcuts. Surfaces with a keymap
    /// resolve the layout after determining which bindings have focus.
    pub(crate) fn prompt_event_stream(&self) -> impl Stream<Item = TuiEvent> + Send + use<> {
        tokio_stream::StreamExt::map(self.input_stream(), |mut event| {
            if let TuiEvent::Key(key) = &mut event
                && let Some(fallback) = crate::key_hint::base_layout_shortcut(*key)
            {
                *key = fallback;
            }
            event
        })
    }

    pub(crate) fn input_stream(&self) -> TuiEventStream {
        TuiEventStream::new(
            self.event_broker.clone(),
            self.draw_tx.subscribe(),
            self.terminal_focused.clone(),
            #[cfg(unix)]
            self.suspend_context.clone(),
            #[cfg(unix)]
            self.alt_screen_active.clone(),
        )
    }

    /// Overlays and in-place history edits can flush a replay before the scheduled draw.
    fn flush_history_before_draw(&mut self) -> Result<()> {
        let flush = |tui: &mut Self| {
            let screen_size = tui.terminal.last_known_screen_size;
            Self::flush_pending_history_lines(
                &mut tui.terminal,
                &mut tui.pending_history_lines,
                &mut tui.retained_images,
                tui.scrollback,
                screen_size,
            )
        };
        if self.has_deferred_replay_clear() {
            stdout().sync_update(|_| {
                self.apply_deferred_clear()?;
                flush(self)
            })?
        } else {
            flush(self)
        }
    }

    /// Enter alternate screen and expand the viewport to full terminal size, saving the current
    /// inline viewport for restoration when leaving.
    pub fn enter_alt_screen(&mut self) -> Result<()> {
        if self.is_alt_screen_active() {
            return Ok(());
        }
        // History queued before opening an overlay belongs to the inline transcript.
        // Flush before switching screens or expanding an inline overlay's viewport.
        self.flush_history_before_draw()?;
        if !self.alt_screen_enabled {
            return Ok(());
        }
        self.set_shortcut_guide_keyboard_mode(/*enabled*/ false);
        self.terminal
            .clear_frame_images(&mut self.retained_images)?;
        // Entry can change buffers before later input-mode configuration fails.
        self.terminal.invalidate_cursor_state();
        if self.owned_screen {
            // Returning to the shell must not resurrect an editable inline composer.
            self.terminal.hide_cursor()?;
            self.terminal.clear()?;
        }
        let result = ALTERNATE_SCREEN.enter(
            self.terminal.backend_mut(),
            self.mouse_capture.captures_mouse(self.owned_screen),
        );
        if let Some(monitor) = &self.event_broker.size_monitor {
            monitor.reset_mouse();
        }
        self.alt_screen_active
            .store(ALTERNATE_SCREEN.is_active(), Ordering::Relaxed);
        if !self.is_alt_screen_active() {
            return result;
        }
        if self.owned_screen {
            // A newly entered screen may have its own visible cursor state.
            self.terminal.hide_cursor()?;
        }
        if let Ok(size) = self.terminal.size() {
            self.alt_saved_viewport = Some(self.terminal.viewport_area);
            self.terminal.resize(size)?;
            self.terminal.set_viewport_area(ratatui::layout::Rect::new(
                /*x*/ 0,
                /*y*/ 0,
                size.width,
                size.height,
            ));
            if self.is_owned_screen()
                && (self.ambient_pet_image_state.has_sixel_area()
                    || self.pet_picker_preview_image_state.has_sixel_area())
            {
                self.terminal.clear_visible_screen()?;
                self.ambient_pet_image_state.forget_sixel_area();
                self.pet_picker_preview_image_state.forget_sixel_area();
            } else {
                let _ = self.terminal.clear();
            }
        }
        result
    }

    /// Close an overlay, preserving the alternate screen when the session owns it.
    pub fn leave_alt_screen(&mut self) -> Result<()> {
        let input_result = self.set_mouse_capture(MouseCapture::Inherit);
        if self.is_owned_screen() {
            self.terminal.invalidate_viewport();
            return input_result;
        }
        let leave_result = self.leave_alt_screen_for_handoff();
        input_result.and(leave_result)
    }

    /// Yield to the shell even when the session owns the alternate screen.
    fn leave_alt_screen_for_handoff(&mut self) -> Result<()> {
        if !self.alt_screen_enabled || !self.is_alt_screen_active() {
            return Ok(());
        }
        self.set_shortcut_guide_keyboard_mode(/*enabled*/ false);
        self.terminal
            .clear_frame_images(&mut self.retained_images)?;
        let result = ALTERNATE_SCREEN.leave(self.terminal.backend_mut());
        if ALTERNATE_SCREEN.is_active() {
            return result;
        }
        self.terminal.invalidate_cursor_state();
        if let Some(saved) = self.alt_saved_viewport.take() {
            self.terminal.set_viewport_area(saved);
        }
        // The restored main screen does not contain the alternate screen's diff baseline.
        self.terminal.invalidate_viewport();
        self.alt_screen_active.store(false, Ordering::Relaxed);
        result
    }

    pub fn insert_history_lines(&mut self, lines: Vec<Line<'static>>) {
        self.insert_history_lines_with_wrap_policy(lines, HistoryLineWrapPolicy::PreWrap);
    }

    pub fn insert_history_lines_with_wrap_policy(
        &mut self,
        lines: Vec<Line<'static>>,
        wrap_policy: HistoryLineWrapPolicy,
    ) {
        self.insert_history_hyperlink_lines_with_wrap_policy(
            plain_hyperlink_lines(lines),
            wrap_policy,
        );
    }

    pub(crate) fn insert_history_hyperlink_lines_with_wrap_policy(
        &mut self,
        lines: Vec<HyperlinkLine>,
        wrap_policy: HistoryLineWrapPolicy,
    ) {
        if lines.is_empty() {
            return;
        }
        if let Some(last) = self.pending_history_lines.last_mut()
            && last.wrap_policy == wrap_policy
        {
            last.lines.extend(lines);
        } else {
            self.pending_history_lines.push(PendingHistoryLines {
                lines,
                wrap_policy,
                finalized_stream: false,
            });
        }
        self.frame_requester().schedule_frame();
    }

    pub(crate) fn mark_pending_history_finalized(&mut self) {
        if let Some(batch) = self.pending_history_lines.last_mut() {
            batch.finalized_stream = true;
        }
    }

    pub(crate) fn has_pending_finalized_stream(&self) -> bool {
        self.pending_history_lines
            .iter()
            .any(|batch| batch.finalized_stream)
    }

    pub fn clear_pending_history_lines(&mut self) {
        self.pending_history_lines.clear();
        if self.has_deferred_replay_clear() {
            self.clear_on_draw = None;
        }
    }

    pub(crate) fn clear_for_thread_switch(&mut self) -> Result<()> {
        self.clear_on_draw = None;
        if self.is_alt_screen_active() {
            self.leave_alt_screen()?;
        }
        if self.is_owned_screen() {
            self.terminal.clear()?;
        } else {
            self.clear_for_replay()?;
        }
        Ok(())
    }

    fn clear_for_replay(&mut self) -> Result<()> {
        if self.is_alt_screen_active() {
            self.terminal.clear_visible_screen()?;
        } else {
            self.terminal.clear_scrollback_and_visible_screen_ansi()?;
        }
        let mut area = self.terminal.viewport_area;
        if area.y > 0 {
            area.y = 0;
            self.terminal.set_viewport_area(area);
        }
        Ok(())
    }

    /// Keep the current frame visible until the next synchronized draw.
    pub(crate) fn defer_thread_switch_clear(&mut self) {
        self.clear_on_draw = Some(DeferredClear::ThreadSwitch);
    }

    pub(crate) fn has_deferred_thread_switch_clear(&self) -> bool {
        self.clear_on_draw == Some(DeferredClear::ThreadSwitch)
    }

    /// Replace queued inserts and clear the screen when the replay is painted.
    /// An empty replay still clears rows removed by rollback.
    pub(crate) fn queue_history_replay(
        &mut self,
        lines: Vec<HyperlinkLine>,
        wrap_policy: HistoryLineWrapPolicy,
    ) {
        self.pending_history_lines.clear();
        if !self.has_deferred_thread_switch_clear() {
            self.clear_on_draw = Some(DeferredClear::Replay);
        }
        self.insert_history_hyperlink_lines_with_wrap_policy(lines, wrap_policy);
    }

    pub(crate) fn has_deferred_replay_clear(&self) -> bool {
        self.clear_on_draw == Some(DeferredClear::Replay)
    }

    fn apply_deferred_clear(&mut self) -> Result<()> {
        match self.clear_on_draw.take() {
            Some(DeferredClear::ThreadSwitch) => self.clear_for_thread_switch(),
            Some(DeferredClear::Replay) => self.clear_for_replay(),
            None => Ok(()),
        }
    }

    /// Resize the inline viewport for the resize-reflow path.
    ///
    /// Unlike the legacy draw path, this path does not scroll rows above the viewport when the
    /// terminal shrinks. Resize reflow owns rebuilding those rows from transcript source, so
    /// scrolling here would move the viewport once and then replay history into the wrong row.
    fn update_inline_viewport_for_resize_reflow(
        terminal: &mut Terminal,
        height: u16,
        screen_size: Size,
        scrollback: ScrollbackStrategy,
    ) -> Result<bool> {
        let terminal_height_shrank = screen_size.height < terminal.last_known_screen_size.height;
        let terminal_height_grew = screen_size.height > terminal.last_known_screen_size.height;
        let viewport_was_bottom_aligned =
            terminal.viewport_area.bottom() == terminal.last_known_screen_size.height;
        let previous_area = terminal.viewport_area;

        let mut area = terminal.viewport_area;
        area.height = height.min(screen_size.height);
        area.width = screen_size.width;
        let mut needs_full_repaint = false;

        if area.bottom() > screen_size.height {
            let scroll_by = area.bottom() - screen_size.height;
            if !terminal_height_shrank {
                scrollback.grow_viewport(terminal, area.top(), screen_size, scroll_by)?;
            }
            area.y = screen_size.height - area.height;
        } else if terminal_height_grew && viewport_was_bottom_aligned {
            area.y = screen_size.height - area.height;
        }

        if area != terminal.viewport_area {
            let clear_position = Position::new(/*x*/ 0, previous_area.y.min(area.y));
            terminal.set_viewport_area(area);
            terminal.clear_after_position(clear_position)?;
            needs_full_repaint = true;
        }

        Ok(needs_full_repaint)
    }

    /// Write any buffered history lines above the viewport and clear the buffer.
    fn flush_pending_history_lines<B>(
        terminal: &mut CustomTerminal<B>,
        pending_history_lines: &mut Vec<PendingHistoryLines>,
        retained_images: &mut Vec<crate::transcript_image::ImagePlacement>,
        scrollback: ScrollbackStrategy,
        screen_size: Size,
    ) -> Result<()>
    where
        B: Backend<Error = io::Error> + Write,
    {
        while let Some(batch) = pending_history_lines.first() {
            let mode = scrollback.history_insertion_mode(batch.wrap_policy);
            let viewport = terminal.viewport_area;
            // Standard insertion scrolls only above a bottom-aligned viewport when there
            // are at least two history rows (the minimum for a DEC scroll region).
            let preserves_viewport = mode == InsertHistoryMode::Standard
                && viewport.top() > 1
                && viewport.bottom() == screen_size.height
                && screen_size == terminal.last_known_screen_size
                && terminal.virtual_image_base.is_none();
            if retained_images.iter().any(|placement| {
                !preserves_viewport
                    || !placement.image.survives_history_insertion
                    || placement.area.intersection(viewport) != placement.area
            }) {
                terminal.clear_frame_images(retained_images)?;
            }

            // Once insertion starts, an I/O error can leave a prefix on screen. Dequeue
            // this batch first so retrying the remaining batches cannot duplicate that prefix.
            let batch = pending_history_lines.remove(/*index*/ 0);
            crate::insert_history::insert_history_hyperlink_lines_with_mode_and_wrap_policy(
                terminal,
                &batch.lines,
                mode,
                batch.wrap_policy,
                screen_size,
            )?;
        }
        Ok(())
    }

    /// A pager may draw several times while handling an event. Decorate only frames from its owner.
    pub(crate) fn with_shortcut_hud<T>(
        &mut self,
        hud: Option<crate::bottom_pane::ShortcutHud>,
        render: impl FnOnce(&mut Self) -> T,
    ) -> T {
        let previous = std::mem::replace(&mut self.shortcut_hud, hud);
        let result = render(self);
        self.shortcut_hud = previous;
        result
    }

    /// On standalone screens, paste, loss of focus and mouse input dismiss pending chords.
    /// A press on the visible guide belongs to the guide rather than the control beneath it.
    pub(crate) fn dismiss_shortcut_on_input(
        &self,
        event: &TuiEvent,
        matcher: &mut crate::keymap::KeyChordMatcher,
    ) -> bool {
        let covered = match event {
            TuiEvent::Paste(_) | TuiEvent::FocusLost => false,
            TuiEvent::Mouse(mouse) if mouse.kind != crossterm::event::MouseEventKind::Moved => {
                matches!(mouse.kind, crossterm::event::MouseEventKind::Down(_))
                    && self.shortcut_hud_contains(*mouse)
            }
            _ => return false,
        };
        if matcher.cancel() {
            self.frame_requester.schedule_frame();
            return covered;
        }
        false
    }

    pub(crate) fn shortcut_hud_contains(&self, mouse: crossterm::event::MouseEvent) -> bool {
        self.shortcut_hud_area
            .is_some_and(|area| area.contains((mouse.column, mouse.row).into()))
    }

    pub(crate) fn draw_with_shortcut_hud(
        &mut self,
        height: u16,
        hud: Option<crate::bottom_pane::ShortcutHud>,
        draw_fn: impl FnOnce(&mut custom_terminal::Frame),
    ) -> Result<()> {
        self.with_shortcut_hud(hud, |tui| tui.draw(height, draw_fn))
    }

    pub fn draw(
        &mut self,
        height: u16,
        draw_fn: impl FnOnce(&mut custom_terminal::Frame),
    ) -> Result<()> {
        self.refresh_mouse_policy()?;
        let screen_size = self.take_event_screen_size()?;
        // If we are resuming from ^Z, we need to prepare the resume action now so we can apply it
        // in the synchronized update.
        #[cfg(unix)]
        let mut prepared_resume = self
            .suspend_context
            .prepare_resume_action(&mut self.alt_saved_viewport);

        let clear_sixel_on_resize = self.is_owned_screen()
            && screen_size != self.terminal.last_known_screen_size
            && (self.ambient_pet_image_state.has_sixel_area()
                || self.pet_picker_preview_image_state.has_sixel_area());
        // Precompute inline viewport updates that need a cursor-position query before
        // entering the synchronized update, to avoid racing with the event reader.
        let mut pending_viewport_area = if clear_sixel_on_resize {
            None
        } else {
            self.pending_viewport_area(screen_size)?
        };

        ensure_virtual_terminal_processing()?;

        stdout().sync_update(|_| {
            #[cfg(unix)]
            if let Some(prepared) = prepared_resume.take() {
                prepared.apply(self, screen_size)?;
            }

            if self.clear_on_draw.is_some() {
                self.apply_deferred_clear()?;
                pending_viewport_area = None;
            }
            if self.owned_screen && !self.is_alt_screen_active() {
                self.enter_alt_screen()?;
                pending_viewport_area = None;
            }

            let terminal = &mut self.terminal;
            if let Some(new_area) = pending_viewport_area.take() {
                terminal.set_viewport_area(new_area);
                terminal.clear()?;
            }

            let mut area = terminal.viewport_area;
            area.height = height.min(screen_size.height);
            area.width = screen_size.width;
            // If the viewport has expanded, scroll everything else up to make room.
            if area.bottom() > screen_size.height {
                self.scrollback.grow_viewport(
                    terminal,
                    area.top(),
                    screen_size,
                    area.bottom() - screen_size.height,
                )?;
                area.y = screen_size.height - area.height;
            }
            if clear_sixel_on_resize {
                terminal.clear_visible_screen()?;
                // The clear already erased the Sixel pixels. Cleaning their old
                // coordinates after the text redraw could overwrite the new layout.
                self.ambient_pet_image_state.forget_sixel_area();
                self.pet_picker_preview_image_state.forget_sixel_area();
            } else if area != terminal.viewport_area {
                // On startup, the old viewport can still be empty. Clear from the
                // new viewport top so stale shell cells do not show through spaces.
                clear_for_viewport_change(terminal, area)?;
            }
            if area != terminal.viewport_area {
                terminal.set_viewport_area(area);
            }

            Self::flush_pending_history_lines(
                terminal,
                &mut self.pending_history_lines,
                &mut self.retained_images,
                self.scrollback,
                screen_size,
            )?;

            // Update the y position for suspending so Ctrl-Z can place the cursor correctly.
            #[cfg(unix)]
            {
                let area = terminal.viewport_area;
                let inline_area_bottom = if self.alt_screen_active.load(Ordering::Relaxed) {
                    self.alt_saved_viewport
                        .map(|r| r.bottom().saturating_sub(1))
                        .unwrap_or_else(|| area.bottom().saturating_sub(1))
                } else {
                    area.bottom().saturating_sub(1)
                };
                self.suspend_context.set_cursor_y(inline_area_bottom);
            }

            terminal.draw_with_size(screen_size, &mut self.retained_images, |frame| {
                draw_fn(frame);
                self.shortcut_hud_area = self.shortcut_hud.as_ref().map(|hud| hud.paint(frame));
            })
        })??;
        Ok(())
    }

    pub fn draw_ambient_pet_image(
        &mut self,
        request: Option<crate::pets::AmbientPetDraw>,
    ) -> std::result::Result<(), crate::pets::PetImageRenderError> {
        // A missing request must still clear an image drawn before pets were disabled.
        if request.is_none() && self.ambient_pet_image_state == Default::default() {
            return Ok(());
        }
        if let Err(err) = ensure_virtual_terminal_processing() {
            return Err(crate::pets::PetImageRenderError::Terminal(err));
        }

        let terminal = &mut self.terminal;
        terminal.mark_pet_placeholders(request.as_ref());
        let state = &mut self.ambient_pet_image_state;
        stdout().sync_update(|_| {
            match crate::pets::render_ambient_pet_image(terminal.backend_mut(), state, request) {
                Ok(()) => Ok(Ok(())),
                Err(crate::pets::PetImageRenderError::Terminal(err)) => Err(err),
                Err(err @ crate::pets::PetImageRenderError::Asset(_)) => Ok(Err(err)),
            }
        })??
    }

    pub fn draw_pet_picker_preview_image(
        &mut self,
        request: Option<crate::pets::AmbientPetDraw>,
    ) -> std::result::Result<(), crate::pets::PetImageRenderError> {
        if let Err(err) = ensure_virtual_terminal_processing() {
            return Err(crate::pets::PetImageRenderError::Terminal(err));
        }

        let terminal = &mut self.terminal;
        terminal.mark_pet_placeholders(request.as_ref());
        let state = &mut self.pet_picker_preview_image_state;
        stdout().sync_update(|_| {
            match crate::pets::render_pet_picker_preview_image(
                terminal.backend_mut(),
                state,
                request,
            ) {
                Ok(()) => Ok(Ok(())),
                Err(crate::pets::PetImageRenderError::Terminal(err)) => Err(err),
                Err(err @ crate::pets::PetImageRenderError::Asset(_)) => Ok(Err(err)),
            }
        })??
    }

    pub fn clear_ambient_pet_image(
        &mut self,
    ) -> std::result::Result<(), crate::pets::PetImageRenderError> {
        if let Err(err) = ensure_virtual_terminal_processing() {
            return Err(crate::pets::PetImageRenderError::Terminal(err));
        }

        crate::pets::render_ambient_pet_image(
            self.terminal.backend_mut(),
            &mut self.ambient_pet_image_state,
            /*request*/ None,
        )
    }

    /// Draw a frame using the resize-reflow viewport and history insertion rules.
    ///
    /// This is the feature-gated counterpart to `draw`. It intentionally skips
    /// `pending_viewport_area`, whose cursor-position heuristic is part of the legacy path, and
    /// instead lets transcript reflow rebuild scrollback before the frame is rendered.
    pub(crate) fn draw_with_resize_reflow(
        &mut self,
        height: u16,
        screen_size: Size,
        hud: Option<crate::bottom_pane::ShortcutHud>,
        draw_fn: impl FnOnce(&mut custom_terminal::Frame),
    ) -> Result<()> {
        self.refresh_mouse_policy()?;
        // This draw uses the caller's resolved geometry directly, so its reservation is consumed.
        self.screen_size.pending_draw_size = None;
        // If we are resuming from ^Z, we need to prepare the resume action now so we can apply it
        // in the synchronized update.
        #[cfg(unix)]
        let mut prepared_resume = self
            .suspend_context
            .prepare_resume_action(&mut self.alt_saved_viewport);

        ensure_virtual_terminal_processing()?;

        stdout().sync_update(|_| {
            #[cfg(unix)]
            if let Some(prepared) = prepared_resume.take() {
                prepared.apply(self, screen_size)?;
            }

            self.apply_deferred_clear()?;
            if self.owned_screen && !self.is_alt_screen_active() {
                self.enter_alt_screen()?;
            }

            let terminal = &mut self.terminal;
            let needs_full_repaint = Self::update_inline_viewport_for_resize_reflow(
                terminal,
                height,
                screen_size,
                self.scrollback,
            )?;
            // A zero- or one-row history region cannot isolate raw history writes from the
            // viewport, so replayed rows can leave stale cells inside the composer.
            let history_can_overlap_viewport =
                !self.pending_history_lines.is_empty() && terminal.viewport_area.top() <= 1;
            Self::flush_pending_history_lines(
                terminal,
                &mut self.pending_history_lines,
                &mut self.retained_images,
                self.scrollback,
                screen_size,
            )?;

            if needs_full_repaint || history_can_overlap_viewport {
                terminal.invalidate_viewport();
            }

            // Update the y position for suspending so Ctrl-Z can place the cursor correctly.
            #[cfg(unix)]
            {
                let area = terminal.viewport_area;
                let inline_area_bottom = if self.alt_screen_active.load(Ordering::Relaxed) {
                    self.alt_saved_viewport
                        .map(|r| r.bottom().saturating_sub(1))
                        .unwrap_or_else(|| area.bottom().saturating_sub(1))
                } else {
                    area.bottom().saturating_sub(1)
                };
                self.suspend_context.set_cursor_y(inline_area_bottom);
            }

            terminal.draw_with_size(screen_size, &mut self.retained_images, |frame| {
                draw_fn(frame);
                self.shortcut_hud_area = hud.as_ref().map(|hud| hud.paint(frame));
            })
        })??;
        Ok(())
    }

    fn pending_viewport_area(&mut self, screen_size: Size) -> Result<Option<Rect>> {
        let terminal = &mut self.terminal;
        let last_known_screen_size = terminal.last_known_screen_size;
        if screen_size != last_known_screen_size
            && let Ok(cursor_pos) = terminal.get_cursor_position()
        {
            let last_known_cursor_pos = terminal.last_known_cursor_pos;
            // If we resized AND the cursor moved, we adjust the viewport area to keep the
            // cursor in the same position. This is a heuristic that seems to work well
            // at least in iTerm2.
            if cursor_pos.y != last_known_cursor_pos.y {
                let offset = Offset {
                    x: 0,
                    y: cursor_pos.y as i32 - last_known_cursor_pos.y as i32,
                };
                return Ok(Some(terminal.viewport_area.offset(offset)));
            }
        }
        Ok(None)
    }
}

#[cfg(windows)]
fn ensure_virtual_terminal_processing() -> Result<()> {
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Console::ENABLE_PROCESSED_OUTPUT;
    use windows_sys::Win32::System::Console::ENABLE_VIRTUAL_TERMINAL_PROCESSING;
    use windows_sys::Win32::System::Console::GetConsoleMode;
    use windows_sys::Win32::System::Console::GetStdHandle;
    use windows_sys::Win32::System::Console::STD_ERROR_HANDLE;
    use windows_sys::Win32::System::Console::STD_OUTPUT_HANDLE;
    use windows_sys::Win32::System::Console::SetConsoleMode;

    fn enable_for_handle(handle: HANDLE) -> Result<()> {
        if handle == INVALID_HANDLE_VALUE || handle.is_null() {
            return Ok(());
        }

        let mut mode = 0;
        if unsafe { GetConsoleMode(handle, &mut mode) } == 0 {
            return Ok(());
        }

        let requested = ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING;
        if mode & requested == requested {
            return Ok(());
        }

        if unsafe { SetConsoleMode(handle, mode | requested) } == 0 {
            return Err(std::io::Error::last_os_error());
        }

        Ok(())
    }

    let stdout_handle = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) };
    enable_for_handle(stdout_handle)?;

    let stderr_handle = unsafe { GetStdHandle(STD_ERROR_HANDLE) };
    enable_for_handle(stderr_handle)?;

    Ok(())
}

#[cfg(not(windows))]
fn ensure_virtual_terminal_processing() -> Result<()> {
    Ok(())
}
