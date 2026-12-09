//! Keep an idle Escape separate from later typing while a startup color reply is outstanding.
//! Only preparation may restart; every assertion after Escape fails immediately.

use super::PtyCodex;
use super::STARTUP_TIMEOUT;
use super::contains_bytes;
use super::prepare_timed_startup;
use anyhow::Result;
use anyhow::ensure;
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::time::Duration;
use std::time::Instant;

#[tokio::test]
async fn startup_color_reply_idle_escape_preserves_open_typing() -> Result<()> {
    check_idle_escape_typing("Open").await
}

#[tokio::test]
async fn startup_color_reply_idle_escape_preserves_x_typing() -> Result<()> {
    check_idle_escape_typing("x").await
}

async fn prepare_idle_escape() -> Result<(PtyCodex, PathBuf, Instant)> {
    let repo_root = codex_utils_cargo_bin::repo_root()?;
    let codex = codex_utils_cargo_bin::cargo_bin("codex-tui")
        .or_else(|_| codex_utils_cargo_bin::cargo_bin("codex"))?;
    let home = tempfile::tempdir()?;
    prepare_timed_startup(home.path(), &repo_root).await?;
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
    let query_observed_at = Instant::now();
    // Complete only OSC 10. The fixture must not automatically answer OSC 11.
    let mut replies = b"\x1b[1;1R".to_vec();
    for (query, reply) in [
        (b"\x1b[?u".as_slice(), b"\x1b[?7u".as_slice()),
        (b"\x1b[8$p", b"\x1b[8;2$y"),
        (b"\x1b[?1007$p", b"\x1b[?1007;2$y"),
    ] {
        if contains_bytes(&terminal.output, query) {
            replies.extend_from_slice(reply);
        }
    }
    // The DA fallback must follow the keyboard report, as it does in query order.
    // Otherwise an intervening read can permanently mark enhancement unsupported.
    replies.extend_from_slice(b"\x1b[?1;2c\x1b]10;rgb:ffff/ffff/ffff\x1b\\seed-");
    terminal.write_input(&replies)?;
    terminal.palette_answered = true;
    terminal.cursor_answered = true;
    terminal.keyboard_answered = true;
    terminal.wait_for_screen("seed-")?;
    terminal.wait_for_screen("GPT-5.6-Terra")?;
    // Retire the live mode probe so it cannot mask startup-only reply ownership.
    while !contains_bytes(&terminal.output, b"\x1b[?2031$p") {
        terminal.ensure_running()?;
        ensure!(Instant::now() < deadline, "missing live-palette mode query");
        terminal.read_output(Duration::from_millis(/*millis*/ 5))?;
    }
    terminal.write_input(b"\x1b[?2031;0$y")?;
    terminal.write_input(b"\x12")?;
    terminal.wait_for_screen("reverse-i-search:")?;
    Ok((terminal, editor, query_observed_at))
}

async fn check_idle_escape_typing(text: &str) -> Result<()> {
    let mut attempt = 0;
    let (mut terminal, editor, query_observed_at) = loop {
        attempt += 1;
        let (terminal, editor, query_observed_at) = prepare_idle_escape().await?;
        let query_age = query_observed_at.elapsed();
        // Leave the full 250 ms idle-helper allowance inside the 1500 ms guard.
        // A slow startup has not exercised Escape yet; discard that process.
        if query_age < Duration::from_millis(/*millis*/ 1200) {
            break (terminal, editor, query_observed_at);
        }
        eprintln!(
            "idle Escape preparation {attempt}/3 reached search at {query_age:?}; no Escape sent"
        );
        ensure!(
            attempt < 3,
            "could not prepare idle Escape inside the startup reply budget"
        );
    };
    terminal.write_input(b"\x1b")?;

    let idle = observe_input_idle(&mut terminal)?;
    ensure!(
        query_observed_at.elapsed() < Duration::from_millis(/*millis*/ 1500),
        "idle Escape setup missed the startup reply budget"
    );
    eprintln!(
        "idle Escape before {text:?}: input queue drained, idle for {idle:?}, query age {:?}",
        query_observed_at.elapsed()
    );
    terminal.write_input(text.as_bytes())?;
    let expected = format!("seed-{text}");
    // Deferred draw work may outlast a keyboard poll. Keep the typing assertion
    // and subsequent genuine reply inside the original startup query budget.
    let typing_deadline = query_observed_at + Duration::from_millis(/*millis*/ 1700);
    loop {
        terminal.read_output(Duration::from_millis(/*millis*/ 5))?;
        terminal.ensure_running()?;
        if !terminal.screen_contains("reverse-i-search:") && terminal.screen_contains(&expected) {
            break;
        }
        ensure!(
            Instant::now() < typing_deadline,
            "idle Escape captured later typing {text:?}: {}",
            terminal.screen_contents()
        );
    }
    // The key boundary must not retire the genuine outstanding color reply.
    ensure!(
        query_observed_at.elapsed() < Duration::from_millis(/*millis*/ 1700),
        "post-typing color reply missed the startup reply budget"
    );
    terminal.write_input(b"\x1b")?;
    let reply_idle = observe_input_idle(&mut terminal)?;
    eprintln!("post-typing OSC 11 prefix idle for {reply_idle:?}");
    terminal.write_input(b"]11;rgb:0000/0000/0000\x07\x1b[200~-paste\x1b[201~")?;
    let expected = format!("{expected}-paste");
    terminal.wait_for_screen(&expected)?;
    ensure!(!terminal.screen_contains(";rgb:"), "color reply leaked");
    ensure!(
        !editor.with_extension("sh.invoked").exists(),
        "the color reply's BEL opened the external editor"
    );
    terminal.answer_handoff_queries = true;
    terminal.write_input(b"\x07")?;
    let editor_deadline = Instant::now() + STARTUP_TIMEOUT;
    while !editor.with_extension("sh.invoked").exists() {
        terminal.read_output(Duration::from_millis(/*millis*/ 5))?;
        ensure!(
            Instant::now() < editor_deadline,
            "editor control did not run"
        );
    }
    pretty_assertions::assert_eq!(
        std::fs::read_to_string(editor.with_extension("sh.draft"))?,
        expected
    );
    Ok(())
}

pub(super) fn observe_input_idle(terminal: &mut PtyCodex) -> Result<Duration> {
    // Observe that the child consumed Escape, then allow an input-free idle poll.
    // A continuation already queued before that poll is a different case.
    let idle_deadline = Instant::now() + Duration::from_millis(/*millis*/ 250);
    loop {
        let mut unread = 0;
        // SAFETY: the owned slave PTY and initialized integer are valid for this ioctl.
        ensure!(
            unsafe { libc::ioctl(terminal.slave.as_raw_fd(), libc::FIONREAD, &mut unread) } == 0,
            "could not observe the terminal input queue"
        );
        if unread == 0 {
            break;
        }
        ensure!(
            Instant::now() < idle_deadline,
            "reader did not consume Escape"
        );
        terminal.ensure_running()?;
        terminal.read_output(Duration::from_millis(/*millis*/ 5))?;
    }
    let idle_since = Instant::now();
    while idle_since.elapsed() < Duration::from_millis(/*millis*/ 80) {
        // Repaints do not end the input-free interval seen by the reader.
        terminal.read_output(Duration::from_millis(/*millis*/ 5))?;
        terminal.ensure_running()?;
        ensure!(
            Instant::now() < idle_deadline,
            "input idle interval exceeded the fixture deadline"
        );
    }
    Ok(idle_since.elapsed())
}
