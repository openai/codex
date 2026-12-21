//! Derives TUI capabilities from terminal identity and session environment.
//! Keep identity heuristics and probe interpretation private. Callers request capabilities
//! independently so rendering never starts an input probe or freezes live session settings.

#[cfg(windows)]
mod ambiguous_width;
pub(crate) mod images;
pub(crate) mod keyboard_modes;
mod resize_reflow_cap;
#[cfg(unix)]
mod terminal_identity;
pub(crate) mod terminal_probe;
#[cfg(all(test, unix))]
#[path = "terminal_capabilities_tests.rs"]
mod tests;
mod tmux;
mod tmux_clipboard;

use codex_terminal_detection::Multiplexer;
use codex_terminal_detection::TerminalBackend;
use codex_terminal_detection::TerminalInfo;
use codex_terminal_detection::TerminalName;
use codex_terminal_detection::terminal_info;
use std::io::IsTerminal;

pub use codex_terminal_detection::StdoutColorLevel;
pub(crate) use codex_terminal_detection::is_ssh_session;
pub use codex_terminal_detection::stdout_color_level;
pub(crate) use codex_terminal_detection::terminal_color_level;
pub(crate) use codex_terminal_detection::user_agent;
pub(crate) use resize_reflow_cap::resize_reflow_max_rows;
#[cfg(unix)]
pub(crate) use terminal_identity::requires_inline_screen;
pub(crate) use tmux::MouseCapture;
pub(crate) use tmux::sample_mouse;
pub(crate) use tmux_clipboard::copy as copy_to_client_buffer;

#[cfg(target_os = "linux")]
pub(crate) fn is_wsl_session() -> bool {
    crate::clipboard_paste::is_probably_wsl()
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn is_wsl_session() -> bool {
    false
}

/// Image paste can invoke the Windows clipboard helper for this session.
pub(crate) fn needs_image_paste_worker() -> bool {
    is_wsl_session()
}

/// A forwarded terminal can be controlling a different desktop from the one running Codex.
pub(crate) fn can_use_local_desktop() -> bool {
    #[cfg(target_os = "linux")]
    if is_wsl_session()
        || ["DISPLAY", "WAYLAND_DISPLAY"]
            .iter()
            .all(|key| std::env::var_os(key).is_none_or(|v| v.is_empty()))
    {
        return false;
    }
    cfg!(any(target_os = "macos", target_os = "linux", windows))
        && std::io::stdin().is_terminal()
        && direct_stdout()
        && local_desktop_session()
}

fn local_desktop_session() -> bool {
    let terminal = terminal_info();
    let identified = terminal.name != TerminalName::Unknown;
    #[cfg(windows)]
    let identified = identified || {
        use windows_sys::Win32::System::Console::GetConsoleWindow;
        use windows_sys::Win32::UI::WindowsAndMessaging::IsWindowVisible;
        // A real console can have no TERM metadata. Pseudoconsoles have a hidden window.
        // SAFETY: both calls query the current console and transfer no ownership.
        unsafe { IsWindowVisible(GetConsoleWindow()) != 0 }
    };
    // Use this pane's launch environment. A local Rex server may also have
    // unrelated remote connections, and clients can attach after startup.
    let remote_rex = std::env::var("REX_SERVER").is_ok_and(|server| {
        server.contains(':') && !server.starts_with("unix://") && !server.starts_with('/')
    });
    identified
        && terminal.name != TerminalName::Dumb
        && !remote_rex
        && direct_file_session(&terminal)
}

/// Only probe an identified local desktop. A shared terminal can paste from another client.
pub(crate) fn direct_clipboard_session() -> bool {
    let terminal = terminal_info();
    let term = std::env::var("TERM");
    local_desktop_session()
        && !screen_active()
        && !matches!(terminal.name, TerminalName::Rex | TerminalName::WezTerm)
        && !matches!(term.as_deref(), Ok("xterm-rex" | "wezterm" | "wezterm-mux"))
        && std::env::var("REMOTE_CONTAINERS").as_deref() != Ok("true")
        && !has_wezterm_environment()
        && ["REX_SERVER", "REX_BLOCK"]
            .iter()
            .all(|key| std::env::var_os(key).is_none_or(|value| value.is_empty()))
}

fn direct_file_session(terminal: &TerminalInfo) -> bool {
    !terminal.is_vscode_dev_container()
        && !is_ssh_session()
        && std::env::var_os("SSH_CLIENT").is_none()
        && std::env::var_os("MOSH_IP").is_none()
        && !attachable_session()
        && !is_tmux_session()
        && !zellij_session()
        && is_direct_terminal(terminal, std::env::var("TERM").ok().as_deref())
}

fn attachable_session() -> bool {
    std::env::var("HERDR_ENV").is_ok_and(|value| value == "1")
        || std::env::var_os("HC_TERMINAL_ID").is_some_and(|value| !value.is_empty())
}

fn is_tmux_session() -> bool {
    tmux_transport() || std::env::var_os("TMUX_PANE").is_some()
}

fn tmux_transport() -> bool {
    std::env::var_os("TMUX").is_some()
}

fn screen_active() -> bool {
    std::env::var_os("STY").is_some()
}

/// Escape embedded commands for a DCS passthrough transport.
pub(crate) fn escaped_dcs(command: &str) -> String {
    let escaped = command.replace('\x1b', "\x1b\x1b");
    format!("\x1bPtmux;{escaped}\x1b\\")
}

pub(crate) struct SessionCapabilities {
    pub(crate) mouse_capture: MouseCapture,
    virtual_image_base: Option<u32>,
}

impl SessionCapabilities {
    pub(crate) fn virtual_image_base(&self) -> Option<u32> {
        if tmux_transport()
            && !zellij_session()
            && !crossterm::style::Colored::ansi_color_disabled_memoized()
        {
            self.virtual_image_base
        } else {
            None
        }
    }
}

fn zellij_session() -> bool {
    ["ZELLIJ", "ZELLIJ_SESSION_NAME", "ZELLIJ_VERSION"]
        .iter()
        .any(|key| std::env::var_os(key).is_some())
}

fn direct_stdout() -> bool {
    std::io::stdout().is_terminal() && !screen_active()
}

fn is_direct_terminal(terminal: &TerminalInfo, term: Option<&str>) -> bool {
    terminal.multiplexer.is_none()
        && !term.is_some_and(|term| {
            term == "dumb" || term.starts_with("screen") || term.starts_with("tmux")
        })
}

fn direct_terminal_name() -> Option<TerminalName> {
    let terminal = terminal_info();
    (direct_stdout() && is_direct_terminal(&terminal, std::env::var("TERM").ok().as_deref()))
        .then_some(terminal.name)
}

/// Native Rex resolves files on the pane host. Other Unix links identify
/// the file's host explicitly, including when forwarded through SSH.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum FileLinkHost {
    Pane,
    Named(String),
}

pub(crate) fn terminal_file_link_host() -> Option<FileLinkHost> {
    if !std::io::stdout().is_terminal() {
        return None;
    }
    file_link_host()
}

fn has_wezterm_environment() -> bool {
    ["WEZTERM_VERSION", "WEZTERM_EXECUTABLE", "WEZTERM_PANE"]
        .iter()
        .any(|key| std::env::var_os(key).is_some_and(|value| !value.is_empty()))
}

fn needs_macos_file_link_fallback(terminal: &TerminalInfo) -> bool {
    // WezTerm's default open-uri handler hands file URLs to /usr/bin/open
    // without checking what a transcript label points to.
    if terminal.name == TerminalName::WezTerm {
        return true;
    }
    // A multiplexer can hide the terminal name. An explicitly identified
    // client (such as Rex) takes precedence over inherited environment markers.
    if terminal.name == TerminalName::Unknown {
        return has_wezterm_environment();
    }
    // macOS Ghostty 1.4 checks untrusted OSC 8 targets before opening them.
    // Keep sidebar clicks available if we cannot establish that protection.
    // https://github.com/ghostty-org/ghostty/security/advisories/GHSA-cw69-wm67-5pv8
    const SAFE_FILE_OPENER: semver::Version = semver::Version::new(1, 4, 0);
    terminal.name == TerminalName::Ghostty && !reports_at_least(terminal, SAFE_FILE_OPENER)
}

fn file_link_host() -> Option<FileLinkHost> {
    let terminal = terminal_info();
    // An SSH client may run macOS even when the host runs Linux.
    if (cfg!(target_os = "macos") || is_ssh_session() || std::env::var_os("SSH_CLIENT").is_some())
        && needs_macos_file_link_fallback(&terminal)
    {
        return None;
    }
    let term = std::env::var("TERM").ok();
    if terminal.name == TerminalName::Dumb
        || term.as_deref() == Some("dumb")
        || terminal.is_vscode_dev_container()
        || std::env::var_os("MOSH_IP").is_some()
        // A multiplexer or shell can replace VS Code's TERM_PROGRAM.
        || std::env::var("REMOTE_CONTAINERS").as_deref() == Ok("true")
        || std::env::var_os("WSL_INTEROP").is_some()
        || std::env::var_os("WSL_DISTRO_NAME").is_some()
        || (terminal.name == TerminalName::Rex
            && std::env::var_os("REX_BLOCK").is_none_or(|block| block.is_empty()))
    {
        return None;
    }
    // Never turn a local Windows drive into a UNC network share.
    if (cfg!(windows) || terminal.name == TerminalName::Rex)
        && !screen_active()
        && direct_file_session(&terminal)
    {
        return Some(FileLinkHost::Pane);
    }
    codex_config::os_host_name()
        .filter(|name| cfg!(unix) && name != "localhost")
        .map(FileLinkHost::Named)
}

/// Only a local foreground terminal can associate a resume report with this PID.
pub(crate) fn can_report_program_resume() -> bool {
    std::io::stdin().is_terminal()
        && direct_stdout()
        && is_direct_local_terminal(
            &terminal_info(),
            std::env::var("TERM").ok().as_deref(),
            is_ssh_session(),
        )
}

fn is_direct_local_terminal(terminal: &TerminalInfo, term: Option<&str>, ssh: bool) -> bool {
    !ssh && is_direct_terminal(terminal, term)
}

#[cfg(unix)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum LivePalette {
    Notifications,
    FocusOnly,
}

#[cfg(unix)]
pub(crate) fn live_palette() -> Option<LivePalette> {
    if !direct_stdout() {
        return None;
    }
    live_palette_for(
        &terminal_info(),
        std::env::var("TERM").ok().as_deref(),
        is_ssh_session(),
    )
}

#[cfg(unix)]
fn live_palette_for(terminal: &TerminalInfo, term: Option<&str>, ssh: bool) -> Option<LivePalette> {
    if !is_direct_local_terminal(terminal, term, ssh) {
        return None;
    }
    match terminal.name {
        TerminalName::Kitty | TerminalName::Ghostty | TerminalName::Rex | TerminalName::Iterm2 => {
            Some(LivePalette::Notifications)
        }
        _ if is_herdr_pane(terminal) => Some(LivePalette::Notifications),
        // Orca reports focus and OSC 10/11 colors, but mode 2031 is unrecognized.
        TerminalName::Orca => Some(LivePalette::FocusOnly),
        _ => None,
    }
}

#[cfg(unix)]
fn is_herdr_pane(terminal: &TerminalInfo) -> bool {
    terminal.term_program.as_deref() == Some("herdr")
}

/// Measure the console only for a local terminal that shares its width policy with ConPTY.
/// Probe once before entering the alternate screen. Creating even an inactive console buffer
/// while it is active can leave Windows Terminal displaying the alternate screen after exit.
pub(crate) fn ambiguous_width() -> crate::width::AmbiguousWidth {
    #[cfg(windows)]
    if !is_ssh_session() {
        return measured_ambiguous_width(direct_terminal_name(), ambiguous_width::cursor_advance);
    }
    crate::width::AmbiguousWidth::Narrow
}

#[cfg(any(windows, test))]
fn measured_ambiguous_width(
    terminal: Option<TerminalName>,
    measure: impl FnOnce() -> Option<i16>,
) -> crate::width::AmbiguousWidth {
    if terminal == Some(TerminalName::WindowsTerminal) && measure() == Some(3) {
        crate::width::AmbiguousWidth::Wide
    } else {
        crate::width::AmbiguousWidth::Narrow
    }
}

/// A terminal's explicit bidi mode overrides assumptions about its renderer.
/// Silence or an unrecognized mode alone cannot rule out native or partial RTL.
pub(crate) fn needs_bidi_layout(implicit_bidi: Option<bool>) -> bool {
    let Some(name) = direct_terminal_name() else {
        return false;
    };
    if let Some(implicit) = implicit_bidi {
        return !implicit;
    }
    matches!(
        name,
        TerminalName::WindowsTerminal | TerminalName::Ghostty | TerminalName::Alacritty
    )
}

#[cfg(unix)]
pub(crate) fn should_probe_inline_screen() -> bool {
    terminal_info().multiplexer.is_none() && is_ssh_session()
}

#[cfg(unix)]
pub(crate) fn should_probe_kitty_graphics() -> bool {
    let info = terminal_info();
    info.multiplexer.is_none() && is_herdr_pane(&info)
}

pub(crate) fn needs_session_polling(info: &TerminalInfo) -> bool {
    cfg!(unix) && matches!(info.multiplexer, Some(Multiplexer::Tmux { .. }))
}

pub(crate) fn screen_capabilities() -> (ScrollbackStrategy, bool) {
    let info = terminal_info();
    (scrollback_strategy(&info), needs_session_polling(&info))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ScrollbackStrategy {
    Standard,
    ScrollRegionUp,
    FullScreen,
}

pub(crate) fn scrollback_strategy(terminal: &TerminalInfo) -> ScrollbackStrategy {
    if terminal.is_zellij() {
        ScrollbackStrategy::ScrollRegionUp
    } else if terminal.name == TerminalName::WindowsTerminal
        || std::env::var_os("WT_SESSION").is_some()
    {
        ScrollbackStrategy::FullScreen
    } else {
        ScrollbackStrategy::Standard
    }
}

/// How clipboard writes should reach the attached terminal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClipboardCopyMode {
    FallbackOsc52,
    Osc52,
    ClientBuffer,
    /// The native clipboard may belong to a private desktop.
    PreferTerminal {
        native_for_large_copies: bool,
        client_buffer: bool,
    },
}

impl ClipboardCopyMode {
    pub(crate) fn for_terminal(terminal: TerminalName) -> Self {
        if terminal == TerminalName::Rex {
            Self::Osc52
        } else {
            Self::FallbackOsc52
        }
    }
}

pub(crate) struct ClipboardCapabilities {
    pub(crate) copy_mode: ClipboardCopyMode,
    pub(crate) forwarded_x11: bool,
}

impl ClipboardCapabilities {
    pub(crate) fn detect() -> Self {
        let terminal = terminal_info();
        let ssh = is_ssh_session();
        let tmux = is_tmux_session();
        Self {
            copy_mode: if terminal.is_vscode_dev_container() {
                ClipboardCopyMode::PreferTerminal {
                    native_for_large_copies: cfg!(target_os = "linux")
                        && std::env::var_os("WAYLAND_DISPLAY")
                            .is_some_and(|display| !display.is_empty()),
                    client_buffer: tmux,
                }
            } else if tmux {
                ClipboardCopyMode::ClientBuffer
            } else if ssh || attachable_session() {
                // An hc viewer can attach after local startup, so forward copies from the start.
                ClipboardCopyMode::Osc52
            } else {
                ClipboardCopyMode::for_terminal(terminal.name)
            },
            forwarded_x11: ssh && std::env::var("DISPLAY").is_ok_and(|display| !display.is_empty()),
        }
    }
}

/// Prefer Alt+V if Windows-hosted VS Code might consume Ctrl+Alt+V as AltGr.
pub(crate) fn image_paste_shortcut() -> crate::key_hint::KeyBinding {
    image_paste_shortcut_for(is_wsl_session().then(keyboard_modes::detect_vscode_terminal))
}

fn image_paste_shortcut_for(
    wsl_host: Option<keyboard_modes::VscodeDetection>,
) -> crate::key_hint::KeyBinding {
    use crate::key_hint;
    use crossterm::event::KeyCode;
    use keyboard_modes::VscodeDetection;

    let key = KeyCode::Char('v');
    match wsl_host {
        None => key_hint::ctrl(key),
        Some(VscodeDetection::Other) => key_hint::ctrl_alt(key),
        Some(VscodeDetection::VsCode | VscodeDetection::Unknown) => key_hint::alt(key),
    }
}

pub(crate) fn forwards_copy_shortcut() -> bool {
    forwards_copy_shortcut_for(&terminal_info())
}

fn reports_at_least(terminal: &TerminalInfo, minimum: semver::Version) -> bool {
    terminal
        .version
        .as_deref()
        .and_then(|version| semver::Version::parse(version).ok())
        .is_some_and(|version| version >= minimum)
}

pub(crate) fn forwards_copy_shortcut_for(terminal: &TerminalInfo) -> bool {
    terminal.multiplexer.is_none()
        && match terminal.name {
            // Since 1.2, both Ghostty's Cmd-C and Ctrl-Shift-C bindings are
            // "performable": they forward the key if Ghostty has no selection.
            TerminalName::Ghostty => reports_at_least(terminal, semver::Version::new(1, 2, 0)),
            // Kitty's Cmd-C uses copy_or_noop. Its Ctrl-Shift-C consumes the key.
            TerminalName::Kitty => cfg!(target_os = "macos"),
            // Windows Terminal's Copy action forwards its key when unselected,
            // including when the CLI runs in WSL.
            TerminalName::WindowsTerminal => true,
            // VS Code gates Copy on native selection. Only Windows' default
            // (plain Ctrl-C) is also forwarded by the legacy xterm.js encoder.
            TerminalName::VsCode => cfg!(target_os = "windows"),
            TerminalName::AppleTerminal
            | TerminalName::Iterm2
            | TerminalName::WarpTerminal
            | TerminalName::WezTerm
            | TerminalName::Rex
            | TerminalName::Orca
            | TerminalName::Alacritty
            | TerminalName::Konsole
            | TerminalName::GnomeTerminal
            | TerminalName::Vte
            | TerminalName::Dumb
            | TerminalName::Unknown => false,
        }
}

pub(crate) enum Osc52Target {
    Direct,
    EscapedDcs,
    ChunkedDcs,
}

impl Osc52Target {
    pub(crate) fn detect() -> Self {
        if tmux_transport() {
            Self::EscapedDcs
        } else if screen_active() {
            Self::ChunkedDcs
        } else {
            Self::Direct
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PasteOwner {
    Terminal(&'static str),
    Application,
    Unknown,
}

pub(crate) fn paste_owner() -> PasteOwner {
    match keyboard_modes::detect_vscode_terminal() {
        keyboard_modes::VscodeDetection::VsCode => {
            PasteOwner::Terminal("VS Code handles pasting; use its terminal paste command")
        }
        keyboard_modes::VscodeDetection::Other => PasteOwner::Application,
        keyboard_modes::VscodeDetection::Unknown => PasteOwner::Unknown,
    }
}

#[cfg(target_os = "linux")]
mod primary;
#[cfg(target_os = "linux")]
pub(crate) use primary::detect_primary_selection;

#[cfg(not(target_os = "linux"))]
pub(crate) fn detect_primary_selection() -> std::sync::Arc<std::sync::atomic::AtomicBool> {
    Default::default()
}

pub(crate) fn title_encoding() -> crate::terminal_title::TitleEncoding {
    use crate::terminal_title::TitleEncoding;
    // Screen remains an output hop when another multiplexer runs inside it.
    // TERM=screen alone is not sufficient: tmux also commonly uses that TERM.
    if screen_active() {
        TitleEncoding::Ascii
    } else {
        TitleEncoding::Unicode
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum WebLinkDisplay {
    LabelOnly,
    WithDestination,
}

pub(crate) fn web_link_display(terminal: &TerminalInfo, term: Option<&str>) -> WebLinkDisplay {
    if !is_direct_terminal(terminal, term) {
        return WebLinkDisplay::WithDestination;
    }
    match terminal.name {
        TerminalName::Ghostty
        | TerminalName::Iterm2
        | TerminalName::WezTerm
        | TerminalName::Rex
        | TerminalName::Orca
        | TerminalName::Kitty
        | TerminalName::VsCode
        | TerminalName::Alacritty
        | TerminalName::WindowsTerminal
        | TerminalName::Konsole
        | TerminalName::GnomeTerminal
        | TerminalName::Vte => WebLinkDisplay::LabelOnly,
        TerminalName::AppleTerminal
        | TerminalName::WarpTerminal
        | TerminalName::Dumb
        | TerminalName::Unknown => WebLinkDisplay::WithDestination,
    }
}

pub(crate) fn detect_web_link_display() -> WebLinkDisplay {
    if !direct_stdout() {
        return WebLinkDisplay::WithDestination;
    }
    web_link_display(&terminal_info(), std::env::var("TERM").ok().as_deref())
}

// VTE 0.54 introduced a parser that safely ignores unknown OSC sequences.
const MIN_VTE_VERSION_WITH_SAFE_OSC: u32 = 5400;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct TerminalProgramStatusSupport {
    pub(crate) osc_7501: bool,
    pub(crate) osc_21337: bool,
}

pub(crate) fn detect_terminal_program_status_support() -> TerminalProgramStatusSupport {
    terminal_program_status_support(
        &terminal_info(),
        /*stdout_is_terminal*/ std::io::stdout().is_terminal(),
        /*screen_active*/ screen_active(),
    )
}

pub(crate) fn terminal_program_status_support(
    terminal: &TerminalInfo,
    stdout_is_terminal: bool,
    screen_active: bool,
) -> TerminalProgramStatusSupport {
    let osc_7501 = stdout_is_terminal
        && match terminal.backend {
            Some(TerminalBackend::Vte { version }) => {
                version.is_none_or(|version| version >= MIN_VTE_VERSION_WITH_SAFE_OSC)
            }
            None => true,
        };
    let osc_21337 = osc_7501
        && terminal.name == TerminalName::Iterm2
        && terminal.multiplexer.is_none()
        && !screen_active;
    TerminalProgramStatusSupport {
        osc_7501,
        osc_21337,
    }
}

/// Why interactive screen control may be unavailable at launch.
pub fn interactive_terminal_warning() -> Option<&'static str> {
    (terminal_info().name == TerminalName::Dumb).then_some("TERM is set to \"dumb\"")
}

/// Whether stdout supports colored exit messages.
pub fn stdout_supports_color() -> bool {
    stdout_color_level() != StdoutColorLevel::Unknown
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum PointerReset {
    Text,
    Release,
}

impl PointerReset {
    /// Only request CSS pointer shapes when their OSC 22 reset is known.
    pub(crate) fn detect() -> Option<Self> {
        let info = terminal_info();
        if info.multiplexer.is_some() {
            return None;
        }
        match info.name {
            TerminalName::Kitty => Some(Self::Release),
            TerminalName::Ghostty => Some(Self::Text),
            _ => None,
        }
    }
}

pub(crate) fn telemetry_labels() -> (&'static str, &'static str) {
    // Use a fixed category, not the versioned or user-provided terminal identifier.
    let terminal_info = terminal_info();
    let terminal_name = match terminal_info.name {
        TerminalName::AppleTerminal => "apple_terminal",
        TerminalName::Ghostty => "ghostty",
        TerminalName::Rex => "rex",
        TerminalName::Orca => "orca",
        TerminalName::Iterm2 => "iterm2",
        TerminalName::WarpTerminal => "warp",
        TerminalName::VsCode => "vscode",
        TerminalName::WezTerm => "wezterm",
        TerminalName::Kitty => "kitty",
        TerminalName::Alacritty => "alacritty",
        TerminalName::Konsole => "konsole",
        TerminalName::GnomeTerminal => "gnome_terminal",
        TerminalName::Vte => "vte",
        TerminalName::WindowsTerminal => "windows_terminal",
        TerminalName::Dumb => "dumb",
        TerminalName::Unknown => "unknown",
    };
    let multiplexer = match terminal_info.multiplexer {
        Some(Multiplexer::Tmux { .. }) => "tmux",
        Some(Multiplexer::Zellij { .. }) => "zellij",
        None => "none",
    };
    (terminal_name, multiplexer)
}

pub(crate) struct NotificationCapabilities {
    pub(crate) osc9: bool,
    pub(crate) dcs_passthrough: bool,
    pub(crate) max_body_bytes: usize,
    pub(crate) focused_notice: Option<&'static str>,
}

impl NotificationCapabilities {
    pub(crate) fn detect() -> Self {
        Self::for_terminal(&terminal_info())
    }

    pub(crate) fn for_terminal(info: &TerminalInfo) -> Self {
        // Ghostty has a fixed notification buffer and suppresses focused banners.
        let ghostty = info.name == TerminalName::Ghostty;
        Self {
            osc9: matches!(
                info.name,
                TerminalName::Ghostty
                    | TerminalName::Iterm2
                    | TerminalName::Kitty
                    | TerminalName::WarpTerminal
                    | TerminalName::WezTerm
            ),
            dcs_passthrough: matches!(info.multiplexer, Some(Multiplexer::Tmux { .. })),
            max_body_bytes: if ghostty { 255 } else { usize::MAX },
            focused_notice: ghostty.then_some("Test sent · Ghostty hides banners while focused"),
        }
    }
}
