//! Terminal keyboard enhancement setup and teardown helpers.
//!
//! The TUI pairs pushes and pops on each screen's keyboard enhancement stack, but
//! process exit gets a stronger reset so the parent shell does not inherit enhanced key
//! reporting if a terminal misses the normal stack pop.
//! Windows terminal detection has a deadline, including WSL interop process launch.
//! Inconclusive detection keeps keyboard enhancements disabled on WSL.

use std::fmt;
use std::io::Write;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use codex_terminal_detection::TerminalName;
use codex_terminal_detection::terminal_info;
use crossterm::Command;
use crossterm::event::KeyboardEnhancementFlags;
use crossterm::event::PopKeyboardEnhancementFlags;
use crossterm::event::PushKeyboardEnhancementFlags;
use ratatui::crossterm::execute;

const DISABLE_KEYBOARD_ENHANCEMENT_ENV_VAR: &str = "CODEX_TUI_DISABLE_KEYBOARD_ENHANCEMENT";
static REPORTS_KEY_RELEASES: AtomicBool = AtomicBool::new(/*v*/ false);

pub(crate) fn set_modifier_key_reporting(
    writer: &mut impl Write,
    enabled: bool,
) -> std::io::Result<()> {
    // Kitty reports standalone modifiers in all-keys mode. Change only that
    // bit on the current screen because it also affects printable input.
    writer.write_all(if enabled {
        b"\x1b[=8;2u"
    } else {
        b"\x1b[=8;3u"
    })?;
    writer.flush()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum VscodeDetection {
    VsCode,
    Other,
    Unknown,
}

pub(crate) fn keyboard_enhancement_disabled() -> bool {
    let disable_env = std::env::var(DISABLE_KEYBOARD_ENHANCEMENT_ENV_VAR).ok();
    let is_wsl = super::is_wsl_session();
    let vscode_detection = if is_wsl {
        detect_vscode_terminal()
    } else {
        VscodeDetection::Other
    };
    keyboard_enhancement_disabled_for(disable_env.as_deref(), is_wsl, vscode_detection)
}

#[cfg(not(unix))]
pub(crate) fn detect_keyboard_enhancement_supported() -> bool {
    // Non-Unix startup keeps the existing crossterm keyboard probe path because it already knows
    // how to interpret platform-specific event sources.
    !keyboard_enhancement_disabled()
        && crossterm::terminal::supports_keyboard_enhancement().unwrap_or(/*default*/ false)
}

fn keyboard_enhancement_disabled_for(
    disable_env: Option<&str>,
    is_wsl: bool,
    vscode_detection: VscodeDetection,
) -> bool {
    if let Some(disabled) = parse_bool_env(disable_env) {
        return disabled;
    }

    // VS Code running a WSL shell can hide TERM_PROGRAM from the Linux process
    // environment. If the Windows-side probe is inconclusive, avoid enabling the
    // keyboard mode that can break dead-key composition in VS Code on WSL.
    is_wsl
        && matches!(
            vscode_detection,
            VscodeDetection::VsCode | VscodeDetection::Unknown
        )
}

fn parse_bool_env(value: Option<&str>) -> Option<bool> {
    match value.map(str::trim) {
        Some("1") => Some(true),
        Some(value) if value.eq_ignore_ascii_case("true") => Some(true),
        Some(value) if value.eq_ignore_ascii_case("yes") => Some(true),
        Some("0") => Some(false),
        Some(value) if value.eq_ignore_ascii_case("false") => Some(false),
        Some(value) if value.eq_ignore_ascii_case("no") => Some(false),
        _ => None,
    }
}

/// Check immediately after a task activation press. With legacy VT input,
/// ConPTY writes a down/up pair together for each repeated character.
/// With Win32 input enabled, the physical release normally arrives later.
/// A buffered tap can look like a pair, so keep the guard when ambiguous.
pub(crate) fn activation_release_may_be_paired() -> bool {
    #[cfg(windows)]
    if std::io::IsTerminal::is_terminal(&std::io::stdin()) {
        use std::os::windows::io::AsRawHandle;
        return super::terminal_probe::release_may_be_queued(std::io::stdin().as_raw_handle());
    }
    false
}

pub(super) fn running_in_vscode_terminal() -> bool {
    detect_vscode_terminal() == VscodeDetection::VsCode
}

pub(super) fn detect_vscode_terminal() -> VscodeDetection {
    if terminal_info().name == TerminalName::VsCode {
        VscodeDetection::VsCode
    } else {
        windows_vscode_detection()
    }
}

fn windows_vscode_detection() -> VscodeDetection {
    #[cfg(target_os = "linux")]
    {
        static WINDOWS_VSCODE_DETECTION: std::sync::OnceLock<VscodeDetection> =
            std::sync::OnceLock::new();
        *WINDOWS_VSCODE_DETECTION.get_or_init(read_windows_vscode_detection)
    }

    #[cfg(not(target_os = "linux"))]
    {
        VscodeDetection::Unknown
    }
}

#[cfg(target_os = "linux")]
fn read_windows_vscode_detection() -> VscodeDetection {
    if !super::is_wsl_session() {
        return VscodeDetection::Other;
    }
    read_windows_vscode_detection_with_timeout(
        || {
            let executable = codex_utils_path::system_executable("cmd.exe")?;
            std::process::Command::new(executable)
                .args(["/d", "/s", "/c", "set TERM_PROGRAM"])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .spawn()
                .ok()
        },
        std::time::Duration::from_secs(/*secs*/ 1),
    )
}

#[cfg(any(target_os = "linux", all(test, unix)))]
fn read_windows_vscode_detection_with_timeout(
    spawn: impl FnOnce() -> Option<std::process::Child> + Send + 'static,
    timeout: std::time::Duration,
) -> VscodeDetection {
    let deadline = std::time::Instant::now() + timeout;
    let (sender, receiver) = std::sync::mpsc::channel();
    // WSL interop can block inside spawn itself. Keep launch and cleanup off the
    // startup thread; the OnceLock caches a timeout so this worker is not retried.
    let worker = std::thread::Builder::new()
        .name("windows-term-program".into())
        .spawn(move || {
            let output = (|| {
                let mut child = spawn()?;
                while std::time::Instant::now() < deadline {
                    match child.try_wait() {
                        Ok(Some(_)) => return child.wait_with_output().ok(),
                        Ok(None) => {
                            std::thread::sleep(std::time::Duration::from_millis(/*millis*/ 10))
                        }
                        Err(_) => break,
                    }
                }
                let _ = child.kill();
                let _ = child.wait();
                None
            })();
            let _ = sender.send(output);
        });
    if worker.is_err() {
        return VscodeDetection::Unknown;
    }

    let Ok(Some(output)) =
        receiver.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
    else {
        return VscodeDetection::Unknown;
    };
    if !output.status.success() {
        // `cmd.exe /c set TERM_PROGRAM` exits with 1 when the variable is absent.
        return if output.status.code() == Some(1) {
            VscodeDetection::Other
        } else {
            VscodeDetection::Unknown
        };
    }

    let output = String::from_utf8_lossy(&output.stdout);
    let term_program = output
        .lines()
        .find_map(|line| line.trim_end_matches('\r').strip_prefix("TERM_PROGRAM="))
        .filter(|value| !value.trim().is_empty());
    if term_program.is_some_and(|value| value.eq_ignore_ascii_case("vscode")) {
        VscodeDetection::VsCode
    } else {
        VscodeDetection::Other
    }
}

#[cfg(all(test, unix))]
#[path = "windows_term_program_tests.rs"]
mod windows_term_program_tests;

/// Restore keyboard reporting and return the settings from the same tmux probe.
pub(crate) fn enable_keyboard_enhancement(writer: &mut impl Write) -> super::SessionCapabilities {
    let tmux_options = super::tmux::options();
    let capabilities = super::SessionCapabilities {
        mouse_capture: tmux_options.mouse_capture,
        virtual_image_base: tmux_options.kitty_image_base,
    };
    if keyboard_enhancement_disabled() {
        set_reports_key_releases(/*reports*/ false);
        return capabilities;
    }

    let running_in_tmux_session = running_in_tmux_session();
    let tmux_extended_keys_format = if running_in_tmux_session {
        tmux_options.extended_keys_format.as_deref()
    } else {
        None
    };

    let flags = keyboard_enhancement_flags(
        terminal_info().name,
        running_in_tmux_session,
        tmux_extended_keys_format,
    );
    let result = execute!(
        writer,
        DisableModifyOtherKeys,
        PushKeyboardEnhancementFlags(flags)
    );
    set_reports_key_releases(
        result.is_ok() && flags.contains(KeyboardEnhancementFlags::REPORT_EVENT_TYPES),
    );

    if tmux_should_enable_modify_other_keys_for(running_in_tmux_session, tmux_extended_keys_format)
    {
        let _ = execute!(writer, EnableModifyOtherKeys);
    }
    capabilities
}

fn keyboard_enhancement_flags(
    terminal_name: TerminalName,
    running_in_tmux_session: bool,
    tmux_extended_keys_format: Option<&str>,
) -> KeyboardEnhancementFlags {
    let flags = KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
        | KeyboardEnhancementFlags::REPORT_ALTERNATE_KEYS;

    // iTerm and Ghostty can leak shortcut release events that the terminal consumes.
    // tmux's xterm key format also loses Shift-Enter when event types are
    // reported. An unavailable/unrecognized tmux probe must take the same safe
    // fallback. Preserve repeat classification on confirmed csi-u transports.
    if matches!(terminal_name, TerminalName::Ghostty | TerminalName::Iterm2)
        || (running_in_tmux_session && !matches!(tmux_extended_keys_format, Some("csi-u")))
    {
        flags
    } else {
        flags | KeyboardEnhancementFlags::REPORT_EVENT_TYPES
    }
}

pub(crate) fn supports_modifier_key_reporting(enhanced_keys_supported: bool) -> bool {
    !cfg!(windows) && enhanced_keys_supported && reports_key_releases()
}

pub(crate) fn reports_key_releases() -> bool {
    REPORTS_KEY_RELEASES.load(Ordering::Relaxed)
}

pub(crate) fn set_reports_key_releases(reports: bool) {
    REPORTS_KEY_RELEASES.store(reports, Ordering::Relaxed);
}

fn running_in_tmux_session() -> bool {
    tmux_session_detected(
        std::env::var("TMUX").ok().as_deref(),
        std::env::var("TMUX_PANE").ok().as_deref(),
    )
}

fn tmux_session_detected(tmux: Option<&str>, tmux_pane: Option<&str>) -> bool {
    tmux.is_some() || tmux_pane.is_some()
}

fn tmux_should_enable_modify_other_keys_for(
    running_in_tmux_session: bool,
    extended_keys_format: Option<&str>,
) -> bool {
    // Only request mode 2 when tmux confirms csi-u formatting. Older tmux
    // versions do not expose this option and may emit xterm-style sequences,
    // which crossterm does not parse consistently for modified keys.
    running_in_tmux_session && matches!(extended_keys_format, Some("csi-u"))
}

pub(crate) fn restore_keyboard_enhancement_stack(writer: &mut impl Write) {
    if execute!(writer, PopKeyboardEnhancementFlags, DisableModifyOtherKeys).is_ok() {
        set_reports_key_releases(/*reports*/ false);
    }
}

pub(crate) fn reset_keyboard_reporting_after_exit(writer: &mut impl Write) {
    if execute!(
        writer,
        PopKeyboardEnhancementFlags,
        ResetKeyboardEnhancementFlags,
        DisableModifyOtherKeys
    )
    .is_ok()
    {
        set_reports_key_releases(/*reports*/ false);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ResetKeyboardEnhancementFlags;

impl Command for ResetKeyboardEnhancementFlags {
    fn write_ansi(&self, f: &mut impl fmt::Write) -> fmt::Result {
        f.write_str("\x1b[<u")
    }

    #[cfg(windows)]
    fn execute_winapi(&self) -> std::io::Result<()> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "keyboard enhancement reset is not implemented for the legacy Windows API",
        ))
    }

    #[cfg(windows)]
    fn is_ansi_code_supported(&self) -> bool {
        false
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct EnableModifyOtherKeys;

impl Command for EnableModifyOtherKeys {
    fn write_ansi(&self, f: &mut impl fmt::Write) -> fmt::Result {
        f.write_str("\x1b[>4;2m")
    }

    #[cfg(windows)]
    fn execute_winapi(&self) -> std::io::Result<()> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "modifyOtherKeys enable is not implemented for the legacy Windows API",
        ))
    }

    #[cfg(windows)]
    fn is_ansi_code_supported(&self) -> bool {
        false
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DisableModifyOtherKeys;

impl Command for DisableModifyOtherKeys {
    fn write_ansi(&self, f: &mut impl fmt::Write) -> fmt::Result {
        f.write_str("\x1b[>4;0m")
    }

    #[cfg(windows)]
    fn execute_winapi(&self) -> std::io::Result<()> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "modifyOtherKeys reset is not implemented for the legacy Windows API",
        ))
    }

    #[cfg(windows)]
    fn is_ansi_code_supported(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::DisableModifyOtherKeys;
    use super::EnableModifyOtherKeys;
    use super::ResetKeyboardEnhancementFlags;
    use super::VscodeDetection;
    use super::keyboard_enhancement_disabled_for;
    use super::keyboard_enhancement_flags;
    use super::parse_bool_env;
    use super::tmux_session_detected;
    use super::tmux_should_enable_modify_other_keys_for;
    use codex_terminal_detection::TerminalName;
    use crossterm::Command;
    use crossterm::event::PushKeyboardEnhancementFlags;
    use pretty_assertions::assert_eq;

    fn ansi_for(command: impl Command) -> String {
        let mut out = String::new();
        command.write_ansi(&mut out).unwrap();
        out
    }

    #[test]
    fn keyboard_enhancement_suppresses_release_reporting_for_iterm() {
        assert_eq!(
            ansi_for(PushKeyboardEnhancementFlags(keyboard_enhancement_flags(
                TerminalName::Iterm2,
                /*running_in_tmux_session*/ false,
                /*tmux_extended_keys_format*/ None
            ))),
            "\x1b[>5u"
        );
    }

    #[test]
    fn keyboard_enhancement_suppresses_release_reporting_for_ghostty() {
        assert_eq!(
            ansi_for(PushKeyboardEnhancementFlags(keyboard_enhancement_flags(
                TerminalName::Ghostty,
                /*running_in_tmux_session*/ false,
                /*tmux_extended_keys_format*/ None
            ))),
            "\x1b[>5u"
        );
    }

    #[test]
    fn keyboard_enhancement_preserves_repeat_reporting_for_kitty() {
        assert_eq!(
            ansi_for(PushKeyboardEnhancementFlags(keyboard_enhancement_flags(
                TerminalName::Kitty,
                /*running_in_tmux_session*/ false,
                /*tmux_extended_keys_format*/ None
            ))),
            "\x1b[>7u"
        );
    }

    #[test]
    fn keyboard_enhancement_preserves_repeat_reporting_for_csi_u_tmux() {
        assert_eq!(
            ansi_for(PushKeyboardEnhancementFlags(keyboard_enhancement_flags(
                TerminalName::Kitty,
                /*running_in_tmux_session*/ true,
                Some("csi-u")
            ))),
            "\x1b[>7u"
        );
    }

    #[test]
    fn keyboard_enhancement_preserves_shift_enter_for_xterm_tmux() {
        assert_eq!(
            ansi_for(PushKeyboardEnhancementFlags(keyboard_enhancement_flags(
                TerminalName::Kitty,
                /*running_in_tmux_session*/ true,
                Some("xterm")
            ))),
            "\x1b[>5u"
        );
    }

    #[test]
    fn keyboard_enhancement_preserves_repeat_reporting_for_unknown_terminals() {
        assert_eq!(
            ansi_for(PushKeyboardEnhancementFlags(keyboard_enhancement_flags(
                TerminalName::Unknown,
                /*running_in_tmux_session*/ false,
                /*tmux_extended_keys_format*/ None
            ))),
            "\x1b[>7u"
        );
    }

    #[test]
    fn keyboard_enhancement_uses_conservative_flags_when_tmux_format_is_unknown() {
        assert_eq!(
            ansi_for(PushKeyboardEnhancementFlags(keyboard_enhancement_flags(
                TerminalName::Unknown,
                /*running_in_tmux_session*/ true,
                /*tmux_extended_keys_format*/ None,
            ))),
            "\x1b[>5u"
        );
    }

    #[test]
    fn keyboard_enhancement_env_flag_parses_common_values() {
        assert_eq!(parse_bool_env(Some("1")), Some(true));
        assert_eq!(parse_bool_env(Some("true")), Some(true));
        assert_eq!(parse_bool_env(Some("YES")), Some(true));
        assert_eq!(parse_bool_env(Some("0")), Some(false));
        assert_eq!(parse_bool_env(Some("false")), Some(false));
        assert_eq!(parse_bool_env(Some("NO")), Some(false));
        assert_eq!(parse_bool_env(Some("unexpected")), None);
        assert_eq!(parse_bool_env(/*value*/ None), None);
    }

    #[test]
    fn keyboard_enhancement_auto_disables_for_vscode_or_unknown_in_wsl() {
        for detection in [
            VscodeDetection::VsCode,
            VscodeDetection::Other,
            VscodeDetection::Unknown,
        ] {
            assert_eq!(
                keyboard_enhancement_disabled_for(
                    /*disable_env*/ None, /*is_wsl*/ true, detection
                ),
                detection != VscodeDetection::Other,
            );
            assert!(!keyboard_enhancement_disabled_for(
                /*disable_env*/ None, /*is_wsl*/ false, detection
            ));
        }
    }

    #[test]
    fn keyboard_enhancement_env_flag_overrides_auto_detection() {
        for detection in [
            VscodeDetection::VsCode,
            VscodeDetection::Other,
            VscodeDetection::Unknown,
        ] {
            assert!(!keyboard_enhancement_disabled_for(
                Some("0"),
                /*is_wsl*/ true,
                detection
            ));
            assert!(keyboard_enhancement_disabled_for(
                Some("1"),
                /*is_wsl*/ false,
                detection
            ));
        }
    }

    #[test]
    fn tmux_session_detection_accepts_tmux_or_tmux_pane() {
        assert!(tmux_session_detected(
            Some("/tmp/tmux-501/default,1,0"),
            /*tmux_pane*/ None
        ));
        assert!(tmux_session_detected(/*tmux*/ None, Some("%0")));
        assert!(!tmux_session_detected(
            /*tmux*/ None, /*tmux_pane*/ None
        ));
    }

    #[test]
    fn tmux_modify_other_keys_only_requests_confirmed_csi_u_format() {
        assert!(tmux_should_enable_modify_other_keys_for(
            /*running_in_tmux_session*/ true,
            Some("csi-u")
        ));
        assert!(!tmux_should_enable_modify_other_keys_for(
            /*running_in_tmux_session*/ true, /*extended_keys_format*/ None
        ));
        assert!(!tmux_should_enable_modify_other_keys_for(
            /*running_in_tmux_session*/ true,
            Some("xterm")
        ));
        assert!(!tmux_should_enable_modify_other_keys_for(
            /*running_in_tmux_session*/ true,
            Some("")
        ));
        assert!(!tmux_should_enable_modify_other_keys_for(
            /*running_in_tmux_session*/ false,
            Some("csi-u")
        ));
    }

    #[test]
    fn reset_keyboard_enhancement_flags_clears_all_pushed_levels() {
        assert_eq!(ansi_for(ResetKeyboardEnhancementFlags), "\x1b[<u");
    }

    #[test]
    fn enable_modify_other_keys_requests_xterm_keyboard_reporting() {
        assert_eq!(ansi_for(EnableModifyOtherKeys), "\x1b[>4;2m");
    }

    #[test]
    fn disable_modify_other_keys_resets_xterm_keyboard_reporting() {
        assert_eq!(ansi_for(DisableModifyOtherKeys), "\x1b[>4;0m");
    }
}
