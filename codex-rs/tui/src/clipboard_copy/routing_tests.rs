//! Clipboard routing, native ownership, and payload-boundary regressions.

use super::ClipboardCopyMode;
use super::ClipboardLease;
use super::CopyEnvironment;
use super::CopyFormat;
use super::CopyOutcome;
use super::CopyStatus;
use super::OSC52_MAX_RAW_BYTES;
use super::copy_to_clipboard_with;
use codex_terminal_detection::TerminalName;
use pretty_assertions::assert_eq;
use std::cell::RefCell;

#[test]
fn local_tmux_preserves_native_html_when_terminal_silently_rejects_copy() {
    let calls = RefCell::new(Vec::new());
    let result = copy_to_clipboard_with(
        "**hello**",
        CopyFormat::Markdown,
        CopyEnvironment {
            terminal_copy: ClipboardCopyMode::ClientBuffer,
            forwarded_x11: false,
            wsl_session: false,
        },
        |_| {
            // Like default xterm: the command succeeds without delivery.
            calls.borrow_mut().push("tmux");
            Ok(())
        },
        |_| panic!("tmux send succeeded"),
        |text, html| {
            assert_eq!(
                (text, html),
                ("**hello**", Some("<p><strong>hello</strong></p>\n"))
            );
            calls.borrow_mut().push("native");
            Ok(Some(ClipboardLease::test()))
        },
        |_| panic!("native copy succeeded"),
    );
    assert!(matches!(result, Ok(CopyOutcome::Copied(Some(_)))));
    assert_eq!(calls.into_inner(), vec!["native", "tmux"]);
}

#[test]
fn copy_uses_osc52_when_tmux_fails_even_if_native_copy_succeeds() {
    let calls = RefCell::new(Vec::new());
    let result = copy_to_clipboard_with(
        "hello",
        CopyFormat::PlainText,
        CopyEnvironment {
            terminal_copy: ClipboardCopyMode::ClientBuffer,
            forwarded_x11: false,
            wsl_session: false,
        },
        |_| {
            calls.borrow_mut().push("tmux");
            Err("tmux unavailable".into())
        },
        |_| {
            calls.borrow_mut().push("osc52");
            Ok(())
        },
        |text, html| {
            assert_eq!((text, html), ("hello", None));
            calls.borrow_mut().push("native");
            Ok(Some(ClipboardLease::test()))
        },
        |_| panic!("native copy succeeded"),
    );
    assert!(matches!(result, Ok(CopyOutcome::Copied(Some(_)))));
    assert_eq!(calls.into_inner(), vec!["native", "tmux", "osc52"]);
}

fn local_tmux_environment() -> CopyEnvironment {
    CopyEnvironment {
        terminal_copy: ClipboardCopyMode::ClientBuffer,
        forwarded_x11: false,
        wsl_session: false,
    }
}

#[test]
fn terminal_only_copy_reports_the_send_result() {
    let environment = CopyEnvironment {
        terminal_copy: ClipboardCopyMode::PreferTerminal {
            client_buffer: false,
            native_for_large_copies: false,
        },
        forwarded_x11: false,
        wsl_session: false,
    };
    for send in [Ok(()), Err("write failed".to_string())] {
        let result = copy_to_clipboard_with(
            "hello",
            CopyFormat::Markdown,
            environment,
            |_| panic!("not in tmux"),
            |text| {
                assert_eq!(text, "hello");
                send.clone()
            },
            |_, _| panic!("must not write to the container clipboard"),
            |_| panic!("must not write to the WSL clipboard"),
        );
        assert_eq!(
            result.map(|outcome| outcome.store(&mut None)),
            send.map(|()| CopyStatus::Unconfirmed)
        );
    }
}

#[test]
fn oversized_dev_container_copy_can_keep_native_ownership_without_confirming_delivery() {
    let environment = CopyEnvironment {
        terminal_copy: ClipboardCopyMode::PreferTerminal {
            client_buffer: true,
            native_for_large_copies: true,
        },
        ..local_tmux_environment()
    };
    for size in [OSC52_MAX_RAW_BYTES, OSC52_MAX_RAW_BYTES + 1] {
        let text = "x".repeat(size);
        let result = copy_to_clipboard_with(
            &text,
            CopyFormat::PlainText,
            environment,
            |_| Ok(()),
            |_| panic!("no OSC 52 fallback expected"),
            |actual, _| {
                assert_eq!(actual, text);
                Ok(Some(ClipboardLease::test()))
            },
            |_| panic!("must not target the WSL clipboard"),
        );
        let mut lease = None;
        assert_eq!(result.unwrap().store(&mut lease), CopyStatus::Unconfirmed);
        assert_eq!(lease.is_some(), size > OSC52_MAX_RAW_BYTES);
    }
}

#[test]
fn rex_selects_osc52_without_ssh_or_tmux() {
    assert_eq!(
        ClipboardCopyMode::for_terminal(TerminalName::Rex),
        ClipboardCopyMode::Osc52,
    );
}

#[test]
fn osc52_forwarding_runs_even_when_native_copy_succeeds() {
    let calls = RefCell::new(Vec::new());
    let result = copy_to_clipboard_with(
        "hello",
        CopyFormat::PlainText,
        CopyEnvironment {
            terminal_copy: ClipboardCopyMode::Osc52,
            forwarded_x11: false,
            wsl_session: false,
        },
        |_| panic!("forwarding should use OSC 52 directly"),
        |_| {
            calls.borrow_mut().push("osc52");
            Ok(())
        },
        |text, html| {
            assert_eq!((text, html), ("hello", None));
            calls.borrow_mut().push("native");
            Ok(Some(ClipboardLease::test()))
        },
        |_| panic!("native copy succeeded"),
    );

    assert!(matches!(result, Ok(CopyOutcome::Copied(Some(_)))));
    assert_eq!(calls.into_inner(), vec!["native", "osc52"]);
}

#[test]
fn oversized_tmux_copy_preserves_native_copy() {
    for (size, expected_calls) in [
        (OSC52_MAX_RAW_BYTES, vec!["native", "tmux"]),
        (OSC52_MAX_RAW_BYTES + 1, vec!["native", "osc52"]),
    ] {
        let text = "x".repeat(size);
        let calls = RefCell::new(Vec::new());
        let result = copy_to_clipboard_with(
            &text,
            CopyFormat::PlainText,
            local_tmux_environment(),
            |actual| {
                assert_eq!(actual, text);
                calls.borrow_mut().push("tmux");
                Ok(())
            },
            |_| {
                calls.borrow_mut().push("osc52");
                Err("payload too large".into())
            },
            |actual, html| {
                assert_eq!((actual, html), (text.as_str(), None));
                calls.borrow_mut().push("native");
                Ok(Some(ClipboardLease::test()))
            },
            |_| panic!("PowerShell fallback should not be needed"),
        );
        assert!(matches!(result, Ok(CopyOutcome::Copied(Some(_)))));
        assert_eq!(calls.into_inner(), expected_calls);
    }
}

#[test]
fn empty_copy_reports_failure_without_touching_clipboards() {
    let result = copy_to_clipboard_with(
        "",
        CopyFormat::PlainText,
        local_tmux_environment(),
        |_| panic!("empty input must not reach tmux"),
        |_| panic!("empty input must not reach OSC 52"),
        |_, _| panic!("empty input must not reach the native clipboard"),
        |_| panic!("empty input must not reach PowerShell"),
    );
    insta::assert_snapshot!(result.err().expect("empty selection should fail"));
}

#[test]
fn confirmed_copy_without_new_lease_preserves_native_ownership() {
    let mut lease = Some(ClipboardLease::test());

    assert_eq!(
        CopyOutcome::Copied(None).store(&mut lease),
        CopyStatus::Confirmed
    );
    assert!(lease.is_some());
}

#[cfg(any(target_os = "linux", target_os = "openbsd"))]
#[test]
#[ignore = "writes to a disposable X11 display without a clipboard manager"]
fn native_copy_keeps_text_and_html_available_after_the_write() {
    let display = std::env::var_os("CODEX_TEST_X11_DISPLAY")
        .expect("set CODEX_TEST_X11_DISPLAY to the disposable DISPLAY");
    assert!(!display.is_empty());
    assert_eq!(std::env::var_os("DISPLAY"), Some(display));
    assert!(std::env::var_os("WAYLAND_DISPLAY").is_none());

    let text = "**hello**";
    let html = "<strong>hello</strong>";
    let clipboard = arboard::Clipboard::new().unwrap();
    let _lease = super::arboard_copy(clipboard, text, Some(html)).unwrap();

    // Opening the reader before the write would itself keep the X11 owner alive.
    let mut reader = arboard::Clipboard::new().unwrap();
    assert_eq!(reader.get_text().unwrap(), text);
    assert_eq!(reader.get().html().unwrap(), html);
}

#[test]
fn screen_forwards_one_complete_osc52_across_bounded_passthrough_strings() {
    for text in ["hello", &"世界".repeat(500)] {
        let sequence = super::osc52_sequence(text, super::Osc52Target::ChunkedDcs).unwrap();
        let chunks = sequence
            .strip_prefix("\x1bP")
            .unwrap()
            .strip_suffix("\x1b\\")
            .unwrap();
        let mut forwarded = String::new();
        for chunk in chunks.split("\x1b\\\x1bP") {
            assert!(chunk.len() < 256);
            forwarded.push_str(chunk);
        }
        assert_eq!(
            forwarded,
            super::osc52_sequence(text, super::Osc52Target::Direct).unwrap()
        );
    }
}
