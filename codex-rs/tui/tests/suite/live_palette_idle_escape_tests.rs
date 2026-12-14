//! Keep live color replies separate from idle Escape, subsequent typing, and interrupt keys.

use super::super::startup_idle_escape::observe_input_idle;
use super::*;
use pretty_assertions::assert_eq;

#[test]
fn live_query_idle_escape_preserves_open_typing() -> Result<()> {
    check_idle_escape_typing("Open")
}

#[test]
fn live_query_idle_escape_preserves_x_typing() -> Result<()> {
    check_idle_escape_typing("x")
}

fn check_idle_escape_typing(text: &str) -> Result<()> {
    let mut terminal = start()?;
    terminal.write_input(RESET)?;
    terminal.expect_report_query(QUERY)?;
    terminal.write_input(&[BLACK, SET, "λ seed-".as_bytes()].concat())?;
    terminal.wait_for_screen("λ seed-")?;
    let dark = terminal
        .draft_color()
        .context("missing initial draft color")?;
    let query_started_at = Instant::now();
    terminal.write_input(NOTICE)?;
    terminal.expect_report_query(QUERY)?;
    terminal.write_input(b"\x12")?;
    terminal.wait_for_screen("reverse-i-search:")?;
    terminal.write_input(b"\x1b")?;
    let idle = observe_input_idle(&mut terminal)?;
    eprintln!("live query Escape before {text:?}: input drained, idle {idle:?}");
    ensure!(
        query_started_at.elapsed() < Duration::from_millis(/*millis*/ 1500),
        "live Escape setup missed the reply budget"
    );
    terminal.write_input(text.as_bytes())?;
    let expected = format!("λ seed-{text}");
    let deadline = Instant::now() + Duration::from_millis(/*millis*/ 250);
    while terminal.screen_contains("reverse-i-search:") || !terminal.screen_contains(&expected) {
        terminal.ensure_running()?;
        ensure!(
            Instant::now() < deadline,
            "live query idle Escape captured later typing {text:?}: {}",
            terminal.screen_contents()
        );
        terminal.read_output(Duration::from_millis(/*millis*/ 5))?;
    }
    // The ordinary key must leave the outstanding color batch available for a split reply.
    terminal.write_input(b"\x1b")?;
    let reply_idle = observe_input_idle(&mut terminal)?;
    eprintln!(
        "live query OSC prefix idle {reply_idle:?}, query age {:?}",
        query_started_at.elapsed()
    );
    ensure!(
        query_started_at.elapsed() < Duration::from_millis(/*millis*/ 1800),
        "split live reply missed its query budget"
    );
    terminal.write_input(&[&WHITE[1..], SET, b"\x1b[200~-paste\x1b[201~"].concat())?;
    let expected = format!("{expected}-paste");
    terminal.wait_for_screen(&expected)?;
    terminal.wait_for_palette(|t| t.draft_color().is_some_and(|color| color != dark))?;
    ensure!(
        !terminal.screen_contains(";rgb:"),
        "live color reply leaked"
    );
    let editor_seed = terminal._codex_home.path().join("editor.seed");
    ensure!(!editor_seed.exists(), "live color BEL opened the editor");

    terminal.answer_handoff_queries = true;
    terminal.write_input(b"\x07")?;
    terminal.wait_for_screen("editor ready")?;
    assert_eq!(std::fs::read_to_string(&editor_seed)?, expected);
    terminal.write_input(b"k\n")?;
    terminal.expect_report_query(STATUS)?;
    terminal.write_input(RESET)?;
    terminal.expect_report_query(QUERY)?;
    terminal.write_input(&[BLACK, SET].concat())?;
    terminal.wait_for_screen("λ edited")?;

    // Interrupt keys remain usable even while a fresh live query is unanswered.
    let interrupts_started_at = Instant::now();
    terminal.write_input(NOTICE)?;
    terminal.expect_report_query(QUERY)?;
    ensure!(
        interrupts_started_at.elapsed() < Duration::from_millis(/*millis*/ 500),
        "interrupt setup missed the live query budget"
    );
    terminal.write_input(b"\x03")?;
    let deadline = Instant::now() + Duration::from_millis(/*millis*/ 250);
    while terminal.screen_contains("λ edited") {
        terminal.ensure_running()?;
        ensure!(Instant::now() < deadline, "live query delayed Ctrl+C");
        terminal.read_output(Duration::from_millis(/*millis*/ 5))?;
    }
    ensure!(
        interrupts_started_at.elapsed() < Duration::from_millis(/*millis*/ 800),
        "Ctrl+D setup missed the live query budget"
    );
    // Ctrl+D renders shutdown feedback before the app waits for the backend and
    // drains terminal reports. Measure the key response while the query is live.
    terminal.answer_handoff_queries = false;
    let start = terminal.output.len();
    let deadline = Instant::now() + Duration::from_secs(/*secs*/ 1);
    terminal.write_input(b"\x04")?;
    while !contains_bytes(&terminal.output[start..], b"Shutting down") {
        terminal.read_output(Duration::from_millis(/*millis*/ 5))?;
        ensure!(Instant::now() < deadline, "live query delayed Ctrl+D");
    }

    // Backend shutdown has its own timeouts. Wait for the exit DA1 as in the
    // other handoff tests, including when it arrived in the feedback read.
    let deadline = Instant::now() + STARTUP_TIMEOUT;
    let query = b"\x1b[c";
    let before_query = loop {
        let output = &terminal.output[start..];
        if let Some(index) = output.windows(query.len()).position(|bytes| bytes == query) {
            break &output[..index];
        }
        terminal.ensure_running()?;
        ensure!(Instant::now() < deadline, "missing exit query after Ctrl+D");
        terminal.read_output(Duration::from_millis(/*millis*/ 5))?;
    };
    ensure!(
        contains_bytes(before_query, b"Shutting down"),
        "terminal drain started before Ctrl+D feedback"
    );
    // A clean exit must follow the reply before the two-second drain timeout.
    let deadline = Instant::now() + Duration::from_secs(/*secs*/ 1);
    terminal.write_input(b"\x1b[?1;2c")?;
    loop {
        if let Some(status) = terminal.child.try_wait()? {
            ensure!(status.success(), "Ctrl+D exited unsuccessfully: {status}");
            break;
        }
        ensure!(Instant::now() < deadline, "Ctrl+D exit stalled after DA1");
        terminal.read_output(Duration::from_millis(/*millis*/ 5))?;
    }
    Ok(())
}
