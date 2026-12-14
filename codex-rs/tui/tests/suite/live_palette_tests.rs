#![cfg(test)]
//! Check color changes on an idle composer and input ownership across an editor handoff.

use super::*;
use pretty_assertions::assert_eq;

#[path = "live_palette_idle_escape_tests.rs"]
mod idle_escape;

const STATUS: &[u8] = b"\x1b[?2031$p";
const UNSUPPORTED: &[u8] = b"\x1b[?2031;0$y";
const RESET: &[u8] = b"\x1b[?2031;2$y";
const SET: &[u8] = b"\x1b[?2031;1$y";
const NOTICE: &[u8] = b"\x1b[?997;2n";
const REFOCUS: &[u8] = b"\x1b[O\x1b[I";
const QUERY: &[u8] = b"\x1b]11;?\x1b\\\x1b[?2031$p";
const BLACK: &[u8] = b"\x1b]11;rgb:0/0/0\x1b\\";
const WHITE: &[u8] = b"\x1b]11;rgb:ffff/ffff/ffff\x07";

fn start() -> Result<PtyCodex> {
    let mut terminal = start_in("kitty")?;
    terminal.expect_report_query(STATUS)?;
    Ok(terminal)
}

fn start_in(term_program: &str) -> Result<PtyCodex> {
    let repo = codex_utils_cargo_bin::repo_root()?;
    let home = tempfile::tempdir()?;
    write_test_config_with_bundled_models(home.path(), &repo)?;
    let editor = home.path().join("editor");
    codex_utils_cargo_bin::write_executable(
        &editor,
        r#"#!/bin/sh
cp "$1" "$0.seed"
printf 'editor ready'
IFS= read -r line
printf '%s' "$line" > "$0.input"
printf 'λ edited' > "$1"
"#,
    )?;
    let codex = codex_utils_cargo_bin::cargo_bin("codex-tui")
        .or_else(|_| codex_utils_cargo_bin::cargo_bin("codex"))?;
    let mut command = Command::new(codex);
    command.env("TERM_PROGRAM", term_program);
    let mut terminal = PtyCodex::start_command(
        command,
        &repo,
        home,
        &[
            "--no-daemon",
            "-c",
            r#"tui.status_line=["thread-id","run-state"]"#,
        ],
        Some(&editor),
    )?;
    terminal.wait_for_startup()?;
    // The model name can appear before the thread attaches. Wait for its ID and
    // run state before sending keys against a live color query.
    terminal.wait_for_screen(" · Ready")?;
    Ok(terminal)
}

impl PtyCodex {
    fn wait_for_palette(&mut self, ready: impl Fn(&Self) -> bool) -> Result<()> {
        let deadline = Instant::now() + FOCUS_INPUT_TIMEOUT;
        while !ready(self) {
            self.ensure_running()?;
            ensure!(
                Instant::now() < deadline,
                "palette test timed out:\n{}",
                self.screen_contents()
            );
            self.read_output(Duration::from_millis(/*millis*/ 10))?;
        }
        Ok(())
    }

    fn expect_report_query(&mut self, query: &[u8]) -> Result<()> {
        self.wait_for_palette(|t| contains_bytes(&t.output, query))
            .with_context(|| format!("expected {query:?}"))?;
        self.output.clear();
        Ok(())
    }

    fn draft_color(&self) -> Option<vt100::Color> {
        let screen = self.parser.screen();
        let (rows, columns) = screen.size();
        (0..rows)
            .flat_map(|row| (0..columns).map(move |column| (row, column)))
            .filter_map(|(row, column)| screen.cell(row, column))
            .find(|cell| cell.contents() == "λ")
            .map(vt100::Cell::bgcolor)
    }
}

#[test]
fn orca_disabled_mode_completes_a_focus_refresh() -> Result<()> {
    let mut terminal = start_in("Orca")?;
    terminal.write_input("λ draft".as_bytes())?;
    terminal.wait_for_screen("λ draft")?;
    let dark = terminal.draft_color().context("missing draft")?;
    terminal.write_input(REFOCUS)?;
    terminal.expect_report_query(QUERY)?;
    terminal.write_input(&[WHITE, RESET].concat())?;
    terminal.wait_for_palette(|t| t.draft_color().is_some_and(|color| color != dark))?;
    assert!(!contains_bytes(&terminal.output, b"\x1b[?2031h"));
    Ok(())
}

#[test]
fn orca_screen_transition_retires_the_previous_query() -> Result<()> {
    let mut terminal = start_in("Orca")?;
    terminal.write_input(REFOCUS)?;
    terminal.expect_report_query(QUERY)?;
    // Opening the theme picker drains input. Queue the old batch behind Enter
    // so its status is discarded before the replacement query.
    terminal.answer_handoff_queries = true;
    terminal.write_input(b"\x1b[200~/config\x1b[201~\r")?;
    terminal.wait_for_screen("Theme")?;
    terminal.write_input(&[b"\r".as_slice(), BLACK, UNSUPPORTED].concat())?;
    terminal.expect_report_query(QUERY)?;
    terminal.answer_handoff_queries = false;
    terminal.write_input(&[WHITE, UNSUPPORTED].concat())?;
    terminal.write_input(b"\x1b")?;
    terminal.wait_for_screen("Theme")?;
    terminal.write_input(b"\x1b")?;
    terminal.wait_for_screen("Ask Codex")?;
    terminal.write_input(b"new draft")?;
    terminal.wait_for_screen("new draft")?;
    terminal.write_input(b"\x07")?;
    terminal.wait_for_palette(|t| {
        t.screen_contains("editor ready")
            || t.screen_contains("Timed out waiting for terminal color reports")
    })?;
    assert!(
        terminal.screen_contains("editor ready"),
        "{}",
        terminal.screen_contents()
    );
    assert!(!contains_bytes(&terminal.output, b"\x1b[c"));
    terminal.write_input(b"k\n")?;
    terminal.wait_for_screen("λ edited")?;
    Ok(())
}

#[test]
fn orca_editor_before_refocus_needs_no_palette_reply() -> Result<()> {
    let mut terminal = start_in("Orca")?;
    let ready = terminal.output.len();
    terminal.write_input(b"draft")?;
    terminal.wait_for_screen("draft")?;
    terminal.write_input(b"\x07")?;
    terminal.wait_for_screen("editor ready")?;
    assert!(!contains_bytes(&terminal.output[ready..], b"\x1b[c"));
    terminal.write_input(b"k\n")?;
    terminal.wait_for_screen("λ edited")
}

#[test]
fn orca_refocus_refreshes_without_owning_a_subscription() -> Result<()> {
    let mut terminal = start_in("Orca")?;
    terminal.write_input("λ draft".as_bytes())?;
    terminal.wait_for_screen("λ draft")?;
    let dark = terminal.draft_color().context("missing draft")?;
    assert!(!contains_bytes(&terminal.output, STATUS));

    terminal.write_input(REFOCUS)?;
    terminal.wait_for_palette(|t| contains_bytes(&t.output, QUERY))?;
    // Refocus again before the first reply. Its late marker must not close
    // the second query and leave the composer on the old background.
    let second = terminal.output.len();
    terminal.write_input(REFOCUS)?;
    terminal.wait_for_palette(|t| contains_bytes(&t.output[second..], QUERY))?;
    terminal.write_input(&[BLACK, UNSUPPORTED, WHITE, UNSUPPORTED].concat())?;
    terminal.wait_for_palette(|t| t.draft_color().is_some_and(|color| color != dark))?;
    let light = terminal
        .draft_color()
        .context("missing draft after refocus")?;
    terminal.write_input(b"x")?;
    terminal.wait_for_screen("λ draftx")?;
    assert_eq!(terminal.draft_color(), Some(light));

    // A late reply must be drained before the editor reads its first key.
    let refocus = terminal.output.len();
    terminal.write_input(REFOCUS)?;
    terminal.wait_for_palette(|t| contains_bytes(&t.output[refocus..], QUERY))?;
    terminal.write_input(b"\x07")?;
    terminal.wait_for_palette(|t| contains_bytes(&t.output[refocus..], b"\x1b[c"))?;
    terminal.write_input(&[BLACK, UNSUPPORTED, b"\x1b[?1;2;4c"].concat())?;
    terminal.wait_for_screen("editor ready")?;
    let resume = terminal.output.len();
    terminal.write_input(b"k\n")?;
    terminal.wait_for_palette(|t| contains_bytes(&t.output[resume..], QUERY))?;
    terminal.write_input(&[BLACK, UNSUPPORTED, b"y"].concat())?;
    terminal.wait_for_screen("λ editedy")?;
    terminal.wait_for_palette(|t| t.draft_color() == Some(dark))?;
    let returned = terminal.draft_color().context("missing edited draft")?;
    insta::assert_snapshot!(
        format!("Draft {dark:?} → refocus {light:?} → editor return {returned:?}"),
        @"Draft Rgb(30, 30, 30) → refocus Rgb(244, 244, 244) → editor return Rgb(30, 30, 30)"
    );
    let home = terminal._codex_home.path();
    assert_eq!(
        std::fs::read_to_string(home.join("editor.seed"))?,
        "λ draftx"
    );
    assert_eq!(std::fs::read(home.join("editor.input"))?, b"k");
    for command in [b"\x1b[?2031h", b"\x1b[?2031l"] {
        assert!(!contains_bytes(&terminal.output, command));
    }
    Ok(())
}

#[test]
fn idle_draft_and_editor_return_use_fresh_colors() -> Result<()> {
    let mut terminal = start()?;
    terminal.write_input(RESET)?;
    terminal.expect_report_query(QUERY)?;
    terminal.write_input(&[BLACK, SET].concat())?;
    terminal.write_input(&[NOTICE, "\x1b[200~λ unsent ".as_bytes()].concat())?;
    terminal.write_input(b"draft\x1b[201~")?;
    terminal.expect_report_query(QUERY)?;
    terminal.write_input(&[BLACK, SET].concat())?;
    terminal.wait_for_screen("λ unsent draft")?;
    let dark = terminal.draft_color().context("missing draft")?;

    // Drop an entire refresh. Typing and subsequent notifications still work.
    terminal.write_input(NOTICE)?;
    terminal.expect_report_query(QUERY)?;
    terminal.write_input(b"!")?;
    terminal.wait_for_screen("λ unsent draft!")?;
    assert_eq!(terminal.draft_color(), Some(dark));
    terminal.write_input(NOTICE)?;
    terminal.expect_report_query(QUERY)?;
    terminal.write_input(&[WHITE, SET].concat())?;
    terminal.wait_for_palette(|t| t.draft_color().is_some_and(|color| color != dark))?;
    let light = terminal.draft_color().context("missing draft")?;

    terminal.write_input(NOTICE)?;
    terminal.expect_report_query(QUERY)?;
    terminal.write_input(b"\x07")?;
    terminal.expect_report_query(b"\x1b[?2031l\x1b[c")?;
    // A successful handoff discards interleaved keys, including an Enter
    // that would otherwise submit the draft as soon as the editor returns.
    terminal.write_input(
        &[
            b"x\x1b]10;rgb:ffff/ffff/ffff\x07".as_slice(),
            BLACK,
            SET,
            b"y\r",
            b"\x1b[?1;2c",
        ]
        .concat(),
    )?;
    terminal.wait_for_screen("editor ready")?;
    terminal.write_input(b"k\n")?;
    terminal.expect_report_query(STATUS)?;
    terminal.write_input(RESET)?;
    terminal.expect_report_query(QUERY)?;
    terminal.write_input(&[BLACK, SET].concat())?;
    terminal.write_input(b"-kept")?;
    terminal.wait_for_screen("λ edited-kept")?;
    terminal.wait_for_palette(|t| t.draft_color() == Some(dark))?;
    let returned = terminal.draft_color().context("missing edited draft")?;
    let home = terminal._codex_home.path();
    assert_eq!(
        std::fs::read_to_string(home.join("editor.seed"))?,
        "λ unsent draft!"
    );
    assert_eq!(std::fs::read(home.join("editor.input"))?, b"k");
    insta::assert_snapshot!(
        format!("Draft {dark:?} → idle {light:?} → editor return {returned:?}"),
        @"Draft Rgb(30, 30, 30) → idle Rgb(244, 244, 244) → editor return Rgb(30, 30, 30)"
    );
    Ok(())
}

#[test]
fn lost_initial_probe_retries_on_refocus() -> Result<()> {
    let mut terminal = start()?;
    // Drop the first mode reply. The reader must check ownership again.
    terminal.write_input("λ draft".as_bytes())?;
    terminal.wait_for_screen("λ draft")?;
    let dark = terminal.draft_color().context("missing draft")?;
    terminal.write_input(REFOCUS)?;
    terminal.expect_report_query(STATUS)?;
    terminal.write_input(RESET)?;
    terminal.expect_report_query(QUERY)?;
    terminal.write_input(&[WHITE, SET].concat())?;
    terminal.wait_for_palette(|t| t.draft_color().is_some_and(|color| color != dark))?;
    terminal.wait_for_screen("λ draft")
}

#[test]
fn focus_regain_refreshes_an_idle_draft_without_a_theme_notice() -> Result<()> {
    let mut terminal = start()?;
    terminal.write_input(RESET)?;
    terminal.expect_report_query(QUERY)?;
    terminal.write_input(&[BLACK, SET, REFOCUS].concat())?;
    terminal.expect_report_query(QUERY)?;

    // Drop the reply. A repeated gain can arrive alongside the first key.
    terminal.write_input("\x1b[Iλ".as_bytes())?;
    terminal.wait_for_screen("λ")?;
    terminal.write_input(b"\x1b[200~ pasted draft\x1b[201~")?;
    terminal.wait_for_screen("λ pasted draft")?;
    assert!(!contains_bytes(&terminal.output, QUERY));
    let initial = terminal.draft_color().context("missing draft")?;

    terminal.write_input(REFOCUS)?;
    terminal.expect_report_query(QUERY)?;
    terminal.write_input(&[b"\x1b]11;rgb:2e/34/40\x1b\\".as_slice(), SET].concat())?;
    terminal.wait_for_palette(|t| t.draft_color().is_some_and(|color| color != initial))?;
    let refreshed = terminal.draft_color().context("missing refreshed draft")?;
    insta::assert_snapshot!(
        format!("Draft {initial:?} → refocus {refreshed:?}"),
        @"Draft Rgb(30, 30, 30) → refocus Rgb(71, 76, 86)"
    );

    Ok(())
}

#[test]
fn inherited_subscription_is_left_to_its_owner() -> Result<()> {
    let mut terminal = start()?;
    terminal.answer_handoff_queries = true;
    terminal.write_input(&[SET, NOTICE, REFOCUS, b"draft"].concat())?;
    terminal.wait_for_screen("draft")?;
    terminal.write_input(b"\x07")?;
    terminal.wait_for_screen("editor ready")?;
    for command in [b"\x1b[?2031h".as_slice(), b"\x1b[?2031l", b"\x1b]11;?"] {
        assert!(!contains_bytes(&terminal.output, command));
    }
    terminal.write_input(b"k\n")?;
    terminal.wait_for_screen("λ edited")
}

#[test]
fn lost_handoff_reply_recovers_theme_updates_before_editor_retry() -> Result<()> {
    let mut terminal = start()?;
    terminal.write_input(RESET)?;
    terminal.expect_report_query(QUERY)?;
    terminal.write_input(&[BLACK, SET, "λ draft".as_bytes()].concat())?;
    terminal.wait_for_screen("λ draft")?;
    let dark = terminal.draft_color().context("missing draft")?;
    terminal.write_input(NOTICE)?;
    terminal.expect_report_query(QUERY)?;
    terminal.write_input(b"\x07")?;
    terminal.expect_report_query(b"\x1b[?2031l\x1b[c")?;
    terminal.write_input(b"!")?;
    terminal.wait_for_screen("Timed out waiting for terminal color reports")?;
    terminal.expect_report_query(STATUS)?;

    // Replies from before the disable arrive while Codex is checking ownership again.
    terminal.write_input(&[WHITE, SET].concat())?;
    terminal.wait_for_screen("λ draft!")?;
    assert_eq!(terminal.draft_color(), Some(dark));
    terminal.write_input(RESET)?;
    terminal.expect_report_query(QUERY)?;
    terminal.write_input(&[BLACK, SET, NOTICE].concat())?;
    terminal.expect_report_query(QUERY)?;
    terminal.write_input(&[WHITE, SET].concat())?;
    terminal.wait_for_palette(|t| t.draft_color().is_some_and(|color| color != dark))?;

    terminal.write_input(b"\x07")?;
    terminal.expect_report_query(b"\x1b[?2031l\x1b[?30000$p")?;
    // Only this attempt's marker can release the terminal to the editor.
    terminal.write_input(b"\x1b[?1;2c\x1b[?30000;0$y")?;
    terminal.wait_for_screen("editor ready")?;
    terminal.write_input(b"k\n")?;
    terminal.wait_for_screen("λ edited")?;
    let home = terminal._codex_home.path();
    assert_eq!(
        std::fs::read_to_string(home.join("editor.seed"))?,
        "λ draft!"
    );
    assert_eq!(std::fs::read(home.join("editor.input"))?, b"k");
    Ok(())
}

#[test]
fn suspend_timeout_preserves_the_draft_and_retries_the_marker_on_exit() -> Result<()> {
    verify_timeout_and_exit(b"\x1b[122;5u", "Press Ctrl+Z to retry")
}

#[test]
fn editor_timeout_preserves_the_draft_and_retries_the_marker_on_exit() -> Result<()> {
    verify_timeout_and_exit(b"\x07", "Timed out waiting for terminal color reports")
}

fn verify_timeout_and_exit(shortcut: &[u8], message: &str) -> Result<()> {
    let mut terminal = start()?;
    terminal.write_input(RESET)?;
    terminal.expect_report_query(QUERY)?;
    terminal.write_input(&[BLACK, SET, "λ edited".as_bytes()].concat())?;
    terminal.wait_for_screen("λ edited")?;
    terminal.output.clear();
    terminal.write_input(shortcut)?;
    terminal.wait_for_palette(|t| contains_bytes(&t.output, b"\x1b[c"))?;
    terminal.write_input(b"!")?;
    terminal.wait_for_screen(message)?;
    terminal.wait_for_screen("λ edited!")?;
    if shortcut == b"\x1b[122;5u" {
        let screen = terminal.screen_contents();
        let line = screen
            .lines()
            .find(|line| line.contains(message))
            .context("missing suspend feedback")?;
        insta::assert_snapshot!(line.trim(), @"■ Press Ctrl+Z to retry. Timed out waiting for terminal color reports.");
    }

    // Clear the draft with Ctrl+U so Ctrl+D quits even while MCP servers are starting.
    terminal.write_input(b"\x15")?;
    terminal.wait_for_screen("Ask Codex to do anything")?;
    terminal.output.clear();
    terminal.write_input(b"\x04")?;
    terminal.wait_for_exit_query(b"\x1b[?30000$p", Instant::now() + STARTUP_TIMEOUT)?;
    assert!(!contains_bytes(&terminal.output, b"\x1b[c"));
    // Exit must consume the matching reply before its two-second fallback.
    let deadline = Instant::now() + Duration::from_millis(/*millis*/ 1500);
    terminal.write_input(b"\x1b[?1;2c")?;
    std::thread::sleep(Duration::from_millis(/*millis*/ 50));
    terminal.ensure_running()?;
    terminal.write_input(b"\x1b[?30000;0$y")?;
    loop {
        terminal.read_output(Duration::from_millis(/*millis*/ 10))?;
        ensure!(
            Instant::now() < deadline,
            "numbered reply did not release exit"
        );
        if let Some(status) = terminal.child.try_wait()? {
            ensure!(status.success(), "exit failed: {status}");
            break;
        }
    }
    terminal.write_input(b"shell\n")?;
    let mut input = [0; 6];
    terminal.slave.read_exact(&mut input)?;
    pretty_assertions::assert_eq!(&input, b"shell\n");
    Ok(())
}
