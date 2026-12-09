//! Exercise a color reply split across the startup probe and the live input reader.

use super::PtyCodex;
use super::STARTUP_TIMEOUT;
use super::contains_bytes;
use super::prepare_timed_startup;
use super::write_test_config_with_bundled_models;
use anyhow::Result;
use anyhow::ensure;
use std::time::Duration;
use std::time::Instant;

enum Continuation {
    DuringProbe,
    AfterReplay,
    EntirelyLate,
}

#[test]
fn startup_color_reply_completed_during_probe_preserves_input() -> Result<()> {
    check_split_color_reply(Continuation::DuringProbe)
}

#[test]
fn startup_color_reply_completed_after_replay_preserves_input() -> Result<()> {
    check_split_color_reply(Continuation::AfterReplay)
}

#[test]
fn startup_color_reply_started_after_probe_preserves_input() -> Result<()> {
    check_split_color_reply(Continuation::EntirelyLate)
}

#[tokio::test]
async fn startup_color_reply_consumed_inside_paste_does_not_delay_escape() -> Result<()> {
    let mut attempt = 0;
    let (mut terminal, query_observed_at) = loop {
        attempt += 1;
        let (mut terminal, query_observed_at) = prepare_consumed_color_paste().await?;
        terminal.ensure_running()?;
        // A stale preparation must not hide a reply that has already leaked into the draft.
        ensure!(!terminal.screen_contains(";rgb:"), "color reply leaked");
        let query_age = query_observed_at.elapsed();
        if query_age < Duration::from_millis(/*millis*/ 1500) {
            break (terminal, query_observed_at);
        }
        eprintln!(
            "consumed-paste preparation {attempt}/3 reached search at {query_age:?}; no Escape sent"
        );
        ensure!(
            attempt < 3,
            "could not prepare consumed-paste Escape inside the startup reply budget"
        );
    };
    ensure!(
        query_observed_at.elapsed() < Duration::from_millis(/*millis*/ 1500),
        "search setup missed the startup color grace window"
    );
    terminal.write_input(b"\x1b")?;
    let escape_deadline = Instant::now() + Duration::from_millis(/*millis*/ 250);
    while terminal.screen_contains("reverse-i-search:") {
        terminal.ensure_running()?;
        terminal.read_output(Duration::from_millis(/*millis*/ 5))?;
        ensure!(
            Instant::now() < escape_deadline,
            "consumed color replies delayed Escape: {}",
            terminal.screen_contents(),
        );
    }
    ensure!(
        terminal.screen_contains("paste-kept"),
        "paste draft was lost"
    );
    ensure!(!terminal.screen_contains(";rgb:"), "color reply leaked");
    Ok(())
}

async fn prepare_consumed_color_paste() -> Result<(PtyCodex, Instant)> {
    let repo_root = codex_utils_cargo_bin::repo_root()?;
    let codex = codex_utils_cargo_bin::cargo_bin("codex-tui")
        .or_else(|_| codex_utils_cargo_bin::cargo_bin("codex"))?;
    let home = tempfile::tempdir()?;
    prepare_timed_startup(home.path(), &repo_root).await?;
    let mut terminal = PtyCodex::start_binary(
        &codex,
        &repo_root,
        home,
        &["--no-daemon", "-c", "check_for_update_on_startup=false"],
        /*editor*/ None,
    )?;
    let deadline = Instant::now() + STARTUP_TIMEOUT;
    while !contains_bytes(&terminal.output, b"\x1b]11;?") {
        terminal.ensure_running()?;
        ensure!(Instant::now() < deadline, "missing startup color query");
        terminal.read_output(Duration::from_millis(/*millis*/ 5))?;
    }
    let query_observed_at = Instant::now();
    let mut input = b"\x1b[200~paste-\x1b]10;rgb:ffff/ffff/ffff\x07kept\
        \x1b]11;rgb:0000/0000/0000\x1b\\\x1b[201~\
        \x1b[1;1R\x1b[?1;2c"
        .to_vec();
    for (query, reply) in [
        (b"\x1b[?u".as_slice(), b"\x1b[?7u".as_slice()),
        (b"\x1b[8$p", b"\x1b[8;2$y"),
        (b"\x1b[?1007$p", b"\x1b[?1007;2$y"),
    ] {
        if contains_bytes(&terminal.output, query) {
            input.extend_from_slice(reply);
        }
    }
    terminal.write_input(&input)?;
    terminal.palette_answered = true;
    terminal.cursor_answered = true;
    terminal.keyboard_answered = true;
    terminal.wait_for_screen("paste-kept")?;
    terminal.wait_for_screen("GPT-5.6-Terra")?;
    // Retire the live-palette mode probe without supplying another RGB reply or
    // handoff marker: neither outstanding startup color slot may be masked here.
    while !contains_bytes(&terminal.output, b"\x1b[?2031$p") {
        terminal.ensure_running()?;
        ensure!(Instant::now() < deadline, "missing live-palette mode query");
        terminal.read_output(Duration::from_millis(/*millis*/ 5))?;
    }
    terminal.write_input(b"\x1b[?2031;0$y")?;
    terminal.write_input(b"\x12")?;
    terminal.wait_for_screen("reverse-i-search:")?;
    Ok((terminal, query_observed_at))
}

fn check_split_color_reply(continuation: Continuation) -> Result<()> {
    let repo_root = codex_utils_cargo_bin::repo_root()?;
    let codex = codex_utils_cargo_bin::cargo_bin("codex-tui")
        .or_else(|_| codex_utils_cargo_bin::cargo_bin("codex"))?;
    let slots: &[u8] = if matches!(continuation, Continuation::EntirelyLate) {
        &[10, 11]
    } else {
        &[11]
    };
    let prefixes: &[&[u8]] = if matches!(continuation, Continuation::EntirelyLate) {
        &[b"\x1b", b"\x1b]"]
    } else {
        &[b"\x1b]"]
    };
    for (&slot, &prefix, terminator) in slots.iter().flat_map(|slot| {
        prefixes.iter().flat_map(move |prefix| {
            [b"\x07".as_slice(), b"\x1b\\"]
                .into_iter()
                .map(move |end| (slot, prefix, end))
        })
    }) {
        let home = tempfile::tempdir()?;
        write_test_config_with_bundled_models(home.path(), &repo_root)?;
        let editor = home.path().join("editor.sh");
        codex_utils_cargo_bin::write_executable(
            &editor,
            "#!/bin/sh\ncp \"$1\" \"$0.draft\" && : > \"$0.invoked\"\n",
        )?;
        let mut terminal = PtyCodex::start_binary(
            &codex,
            &repo_root,
            home,
            &["--no-daemon", "-c", "check_for_update_on_startup=false"],
            Some(&editor),
        )?;
        let deadline = Instant::now() + STARTUP_TIMEOUT;
        while !contains_bytes(&terminal.output, b"\x1b]11;?") {
            terminal.ensure_running()?;
            ensure!(Instant::now() < deadline, "missing startup color query");
            terminal.read_output(Duration::from_millis(/*millis*/ 5))?;
        }
        let query_seen = Instant::now();
        // Do not use answer_startup_queries: it would complete both color replies.
        terminal.write_input(b"\x1b[1;1R\x1b[?1;2c")?;
        let completed_slot = if slot == 10 { 11 } else { 10 };
        terminal
            .write_input(format!("\x1b]{completed_slot};rgb:ffff/ffff/ffff\x1b\\").as_bytes())?;
        for (query, reply) in [
            (b"\x1b[?u".as_slice(), b"\x1b[?7u".as_slice()),
            (b"\x1b[8$p", b"\x1b[8;2$y"),
            (b"\x1b[?1007$p", b"\x1b[?1007;2$y"),
        ] {
            if contains_bytes(&terminal.output, query) {
                terminal.write_input(reply)?;
            }
        }
        terminal.palette_answered = true;
        terminal.cursor_answered = true;
        terminal.keyboard_answered = true;
        if matches!(continuation, Continuation::EntirelyLate) {
            // The entire reply starts after the probe, with an empty replay buffer.
            while query_seen.elapsed() < Duration::from_millis(/*millis*/ 500) {
                terminal.read_output(Duration::from_millis(/*millis*/ 5))?;
            }
            terminal.write_input(b"before-color-")?;
            terminal.wait_for_screen("before-color-")?;
            ensure!(
                query_seen.elapsed() < Duration::from_millis(/*millis*/ 1500),
                "late-prefix fixture missed the startup reply budget"
            );
            terminal.write_input(prefix)?;
        } else {
            // Leave scheduling margin before the shared 250 ms probe deadline.
            while query_seen.elapsed() < Duration::from_millis(/*millis*/ 40) {
                terminal.read_output(Duration::from_millis(/*millis*/ 5))?;
            }
            terminal.write_input(b"before-color-\x1b]")?;
            if matches!(continuation, Continuation::AfterReplay) {
                terminal.wait_for_screen("before-color-")?;
            }
        }
        let prefix_seen = Instant::now();
        while prefix_seen.elapsed() < Duration::from_millis(/*millis*/ 80) {
            // Keep the real input loop running past its 20 ms ambiguity deadline.
            terminal.read_output(Duration::from_millis(/*millis*/ 5))?;
        }
        let reply = format!("\x1b]{slot};rgb:0000/0000/0000");
        terminal.write_input(&reply.as_bytes()[prefix.len()..])?;
        terminal.write_input(terminator)?;
        terminal.write_input(b"after-color")?;
        let marker_deadline = Instant::now() + STARTUP_TIMEOUT;
        loop {
            terminal.read_output(Duration::from_millis(/*millis*/ 5))?;
            terminal.ensure_running()?;
            let screen = terminal.screen_contents();
            ensure!(!screen.contains(";rgb:"), "color reply leaked: {screen}");
            ensure!(
                !editor.with_extension("sh.invoked").exists(),
                "the color reply's BEL opened the external editor",
            );
            if screen.contains("before-color-after-color") {
                break;
            }
            ensure!(
                Instant::now() < marker_deadline,
                "missing typed marker: {screen}"
            );
        }
        terminal.wait_for_screen("GPT-5.6-Terra")?;
        let settle = Instant::now() + Duration::from_millis(/*millis*/ 150);
        while Instant::now() < settle {
            terminal.read_output(Duration::from_millis(/*millis*/ 10))?;
        }
        let screen = terminal.screen_contents();
        ensure!(!screen.contains(";rgb:"), "color reply leaked: {screen}");
        ensure!(
            screen.matches("before-color-after-color").count() == 1,
            "typed marker was lost or duplicated: {screen}",
        );
        ensure!(
            !editor.with_extension("sh.invoked").exists(),
            "the color reply's BEL opened the external editor",
        );
        terminal.ensure_running()?;
        // Intentionally invoke the editor now to verify its sentinel and the entire draft.
        terminal.answer_handoff_queries = true;
        terminal.write_input(b"\x07")?;
        let editor_deadline = Instant::now() + STARTUP_TIMEOUT;
        let draft = editor.with_extension("sh.draft");
        while !editor.with_extension("sh.invoked").exists() {
            terminal.read_output(Duration::from_millis(/*millis*/ 5))?;
            ensure!(
                Instant::now() < editor_deadline,
                "editor control did not run"
            );
        }
        pretty_assertions::assert_eq!(std::fs::read_to_string(draft)?, "before-color-after-color",);
    }
    Ok(())
}
