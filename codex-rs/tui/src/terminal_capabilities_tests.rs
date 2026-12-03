#![cfg(test)]

use super::images::tests::terminal_info_for_test;
use super::live_palette_supported;
use codex_terminal_detection::Multiplexer;
use codex_terminal_detection::TerminalName;
use pretty_assertions::assert_eq;

#[test]
fn live_palette_requires_a_supported_direct_local_terminal() {
    let term = "xterm-256color";
    let tmux = Some(Multiplexer::Tmux { version: None });
    let zellij = Some(Multiplexer::Zellij { version: None });
    for (name, multiplexer, term, ssh, expected) in [
        (TerminalName::Ghostty, None, term, false, true),
        (TerminalName::Rex, None, term, false, true),
        (TerminalName::Kitty, None, term, false, true),
        (TerminalName::Iterm2, None, term, false, false),
        (TerminalName::Unknown, None, term, false, false),
        (TerminalName::Ghostty, None, term, true, false),
        (TerminalName::Ghostty, tmux, term, false, false),
        (TerminalName::Ghostty, zellij, term, false, false),
        (TerminalName::Ghostty, None, "screen-256color", false, false),
        (TerminalName::Ghostty, None, "tmux-256color", false, false),
        (TerminalName::Ghostty, None, "dumb", false, false),
    ] {
        let terminal =
            terminal_info_for_test(name, multiplexer, /*term_program*/ None, Some(term));
        assert_eq!(
            live_palette_supported(&terminal, Some(term), ssh),
            expected,
            "{terminal:?}, ssh={ssh}"
        );
    }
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
