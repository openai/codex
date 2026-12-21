#![cfg(test)]

use super::LivePalette;
use super::images::tests::terminal_info_for_test;
use super::is_direct_local_terminal;
use super::live_palette_for;
use codex_terminal_detection::Multiplexer;
use codex_terminal_detection::TerminalName;
use pretty_assertions::assert_eq;

#[test]
fn ambiguous_width_requires_a_direct_console_and_a_complete_measurement() {
    use crate::width::AmbiguousWidth;

    for terminal in [None, Some(TerminalName::VsCode)] {
        assert_eq!(
            super::measured_ambiguous_width(terminal, || unreachable!()),
            AmbiguousWidth::Narrow
        );
    }
    let terminal = Some(TerminalName::WindowsTerminal);
    for advance in [None, Some(1), Some(2), Some(4)] {
        assert_eq!(
            super::measured_ambiguous_width(terminal, || advance),
            AmbiguousWidth::Narrow
        );
    }
    assert_eq!(
        super::measured_ambiguous_width(terminal, || Some(3)),
        AmbiguousWidth::Wide
    );
}

#[test]
fn program_resume_does_not_require_a_known_terminal_brand() {
    let term = Some("xterm-256color");
    let terminal = terminal_info_for_test(
        TerminalName::Unknown,
        /*multiplexer*/ None,
        /*term_program*/ None,
        term,
    );
    assert!(is_direct_local_terminal(
        &terminal, term, /*ssh*/ false
    ));
    assert!(!is_direct_local_terminal(
        &terminal, term, /*ssh*/ true
    ));
}

#[test]
fn live_palette_requires_a_supported_direct_local_terminal() {
    let term = "xterm-256color";
    let focus_only = Some(LivePalette::FocusOnly);
    let notifications = Some(LivePalette::Notifications);
    let tmux = Some(Multiplexer::Tmux { version: None });
    let zellij = Some(Multiplexer::Zellij { version: None });
    for (name, multiplexer, term, ssh, expected) in [
        (TerminalName::Ghostty, None, term, false, notifications),
        (TerminalName::Rex, None, term, false, notifications),
        (TerminalName::Kitty, None, term, false, notifications),
        (TerminalName::Iterm2, None, term, false, notifications),
        (TerminalName::Unknown, None, term, false, None),
        (TerminalName::Ghostty, None, term, true, None),
        (TerminalName::Ghostty, tmux.clone(), term, false, None),
        (TerminalName::Ghostty, zellij.clone(), term, false, None),
        (TerminalName::Ghostty, None, "screen-256color", false, None),
        (TerminalName::Ghostty, None, "tmux-256color", false, None),
        (TerminalName::Ghostty, None, "dumb", false, None),
        (TerminalName::Orca, None, term, false, focus_only),
        (TerminalName::Orca, None, term, true, None),
        (TerminalName::Orca, tmux, term, false, None),
        (TerminalName::Orca, zellij, term, false, None),
        (TerminalName::Orca, None, "screen-256color", false, None),
        (TerminalName::Orca, None, "tmux-256color", false, None),
    ] {
        let terminal =
            terminal_info_for_test(name, multiplexer, /*term_program*/ None, Some(term));
        assert_eq!(
            live_palette_for(&terminal, Some(term), ssh),
            expected,
            "{terminal:?}, ssh={ssh}"
        );
    }

    let term = Some(term);
    let pane = terminal_info_for_test(
        TerminalName::Unknown,
        /*multiplexer*/ None,
        Some("herdr"),
        term,
    );
    assert_eq!(live_palette_for(&pane, term, /*ssh*/ false), notifications);
    assert_eq!(live_palette_for(&pane, term, /*ssh*/ true), None);
}

#[test]
fn wsl_image_hint_avoids_altgr_when_the_terminal_probe_is_inconclusive() {
    use super::keyboard_modes::VscodeDetection;
    use crate::key_hint;
    use crossterm::event::KeyCode;

    let key = KeyCode::Char('v');
    for (host, hint) in [
        (None, key_hint::ctrl(key)),
        (Some(VscodeDetection::Other), key_hint::ctrl_alt(key)),
        (Some(VscodeDetection::VsCode), key_hint::alt(key)),
        (Some(VscodeDetection::Unknown), key_hint::alt(key)),
    ] {
        assert_eq!(super::image_paste_shortcut_for(host), hint, "{host:?}");
    }
}

#[test]
fn macos_wezterm_falls_back_for_files_only() {
    let term = Some("xterm-256color");
    let terminal = terminal_info_for_test(
        TerminalName::WezTerm,
        /*multiplexer*/ None,
        Some("WezTerm"),
        term,
    );
    assert!(super::needs_macos_file_link_fallback(&terminal));
    assert!(matches!(
        super::web_link_display(&terminal, term),
        super::WebLinkDisplay::LabelOnly
    ));
}

#[test]
fn desktop_and_file_links_follow_the_current_pane() {
    const CHILD: &str = "CODEX_TEST_TERMINAL_FILES";
    let socket = ("REX_SERVER", "unix:///tmp/rex.sock");
    let pane = Some(&super::FileLinkHost::Pane);
    let host = codex_config::os_host_name()
        .filter(|name| name != "localhost")
        .map(super::FileLinkHost::Named);
    let named = host.as_ref();
    let ghostty = ("TERM_PROGRAM", "ghostty");
    let version = "TERM_PROGRAM_VERSION";
    let fallback = if cfg!(target_os = "macos") {
        None
    } else {
        named
    };
    let cases = [
        (&[socket, ("TMUX", "session")][..], false, named),
        (&[socket, ("HERDR_ENV", "1")], false, named),
        (&[("ZELLIJ", "1")], false, named),
        (&[("TERM", "screen-256color")], false, named),
        (
            &[("TMUX", "session"), ("SSH_CLIENT", "client")],
            false,
            named,
        ),
        (&[][..], true, pane),
        (&[socket], true, pane),
        (&[socket, ("REX_BLOCK", "")], true, None),
        (&[("REX_SERVER", "/tmp/rex:local.sock")], true, pane),
        (&[("REX_SERVER", "ssh://devbox")], false, pane),
        (&[("REX_SERVER", "devbox:1234")], false, pane),
        (&[socket, ("SSH_CLIENT", "client")], false, named),
        (&[socket, ("SSH_CONNECTION", "connection")], false, named),
        (&[socket, ("SSH_TTY", "/dev/pts/1")], false, named),
        (&[socket, ("MOSH_IP", "192.0.2.1")], false, None),
        (&[("TERM_PROGRAM", "iTerm.app")], true, named),
        (&[("TERM_PROGRAM", "WezTerm")], true, fallback),
        (&[("TERM_PROGRAM", ""), ("TERM", "wezterm")], true, fallback),
        (
            &[("TERM_PROGRAM", "unknown"), ("WEZTERM_PANE", "1")],
            false,
            fallback,
        ),
        (&[("WEZTERM_PANE", "1")], true, pane),
        (
            &[
                ("TMUX", "session"),
                ("TERM_PROGRAM", "tmux"),
                ("WEZTERM_VERSION", "20240203"),
            ],
            false,
            fallback,
        ),
        (&[ghostty], true, fallback),
        (&[ghostty, (version, "unknown")], true, fallback),
        (&[ghostty, (version, "1.3.1")], true, fallback),
        (&[ghostty, ("SSH_CLIENT", "client")], false, None),
        (
            &[ghostty, (version, "1.4.0"), ("SSH_TTY", "pts")],
            false,
            named,
        ),
        (&[ghostty, (version, "1.4.0-rc.1")], true, fallback),
        (&[ghostty, (version, "1.4.0")], true, named),
        (&[ghostty, (version, "1.4.0+build")], true, named),
        (&[ghostty, (version, "1.10.0")], true, named),
        (
            &[
                ("TMUX", "session"),
                ("TERM_PROGRAM", "tmux"),
                (version, "3.8"),
                ("GHOSTTY_RESOURCES_DIR", "/ghostty"),
            ],
            false,
            if cfg!(target_os = "macos") {
                None
            } else {
                named
            },
        ),
        (&[("TERM_PROGRAM", "unknown")], false, named),
        (
            &[("TERM_PROGRAM", "unknown"), ("REMOTE_CONTAINERS", "true")],
            false,
            None,
        ),
        (
            &[("TMUX", "session"), ("REMOTE_CONTAINERS", "true")],
            false,
            None,
        ),
        (&[("TERM", "dumb")], false, None),
        (
            &[("TERM_PROGRAM", "iTerm.app"), ("SSH_TTY", "pts")],
            false,
            named,
        ),
        (
            &[("TERM_PROGRAM", "vscode"), ("REMOTE_CONTAINERS", "true")],
            false,
            None,
        ),
        (&[("WSL_INTEROP", "socket")], true, None),
    ];
    if let Ok(index) = std::env::var(CHILD) {
        let (env, expected, links) = cases[index.parse::<usize>().unwrap()];
        assert_eq!(super::local_desktop_session(), expected, "{env:?}");
        assert_eq!(super::file_link_host().as_ref(), links, "{env:?}");
        return;
    }
    // Terminal identity is cached per process.
    for (index, (env, _, _)) in cases.into_iter().enumerate() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "terminal_capabilities::tests::desktop_and_file_links_follow_the_current_pane",
            ])
            .env_clear()
            .env("TERM_PROGRAM", "rex")
            .env("REX_BLOCK", "test-block")
            .env("TERM", "xterm-256color")
            .env(CHILD, index.to_string())
            .envs(env.iter().copied())
            .status()
            .unwrap();
        assert!(status.success(), "{env:?}");
    }
}

#[test]
fn hc_clipboard_routing() {
    use super::ClipboardCopyMode::ClientBuffer;
    use super::ClipboardCopyMode::FallbackOsc52;
    use super::ClipboardCopyMode::Osc52;
    use super::ClipboardCopyMode::PreferTerminal;

    const CHILD: &str = "CODEX_TEST_HC_CLIPBOARD_CASE";
    let hc = ("HC_TERMINAL_ID", "local");
    let empty = ("HC_TERMINAL_ID", "");
    let wt = ("WT_SESSION", "session");
    let cases = [
        (&[][..], FallbackOsc52, false),
        (&[("TERM", "xterm-256color")], FallbackOsc52, false),
        (&[wt], FallbackOsc52, false),
        (&[wt, ("SSH_CONNECTION", "test")], Osc52, true),
        (&[empty], FallbackOsc52, false),
        (&[hc], Osc52, false),
        (&[empty, ("HERDR_ENV", "1")], Osc52, false),
        (&[empty, ("TERM_PROGRAM", "rex")], Osc52, false),
        (&[hc, ("SSH_CONNECTION", "test")], Osc52, true),
        (&[hc, ("TMUX", "test")], ClientBuffer, false),
        (
            &[
                hc,
                ("TERM_PROGRAM", "vscode"),
                ("REMOTE_CONTAINERS", "true"),
            ],
            PreferTerminal {
                native_for_large_copies: false,
                client_buffer: false,
            },
            false,
        ),
    ];

    if let Ok(index) = std::env::var(CHILD) {
        let (env, mode, ssh) = cases[index.parse::<usize>().unwrap()];
        let capabilities = super::ClipboardCapabilities::detect();
        assert_eq!(capabilities.copy_mode, mode);
        assert_eq!(capabilities.forwarded_x11, ssh);
        assert_eq!(super::is_ssh_session(), ssh);
        // Only the direct Windows Terminal case here identifies a local desktop.
        assert_eq!(super::direct_clipboard_session(), env == [wt], "{env:?}");
        return;
    }

    // Terminal identity is cached per process.
    for (index, (env, _, _)) in cases.into_iter().enumerate() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "terminal_capabilities::tests::hc_clipboard_routing",
            ])
            .env_clear()
            .env("DISPLAY", ":synthetic")
            .env(CHILD, index.to_string())
            .envs(env.iter().copied())
            .status()
            .unwrap();
        assert!(status.success(), "{env:?}");
    }
}
