#![cfg(test)]
//! Check the composer color and draft across an external editor handoff.

use super::*;

const RESET: &[u8] = b"\x1b[?2031;2$y";
const QUERY: &[u8] = b"\x1b]11;?\x1b\\\x1b[?2031$p";
const WHITE: &[u8] = b"\x1b]11;rgb:ffff/ffff/ffff\x07";

fn start() -> Result<PtyCodex> {
    let repo = codex_utils_cargo_bin::repo_root()?;
    let home = tempfile::tempdir()?;
    write_test_config_with_bundled_models(home.path(), &repo)?;
    let editor = home.path().join("editor");
    codex_utils_cargo_bin::write_executable(&editor, "#!/bin/sh\nprintf 'λ edited' > \"$1\"\n")?;
    let codex = codex_utils_cargo_bin::cargo_bin("codex-tui")
        .or_else(|_| codex_utils_cargo_bin::cargo_bin("codex"))?;
    let mut terminal =
        PtyCodex::start_binary(&codex, &repo, home, &["--no-daemon"], Some(&editor))?;
    terminal.wait_for_startup()?;
    terminal.wait_for_screen("GPT-5.6-Terra")?;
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

fn first_editor_return() -> Result<(PtyCodex, vt100::Color)> {
    let mut terminal = start()?;
    terminal.write_input("λ draft".as_bytes())?;
    terminal.wait_for_screen("λ draft")?;
    let dark = terminal.draft_color().context("missing draft")?;
    terminal.write_input(b"\x07")?;
    terminal.wait_for_palette(|t| contains_bytes(&t.output, QUERY))?;
    terminal.write_input(&[WHITE, RESET].concat())?;
    terminal.wait_for_screen("λ edited")?;
    terminal.wait_for_palette(|t| t.draft_color().is_some_and(|color| color != dark))?;
    Ok((terminal, dark))
}

#[test]
fn editor_return_uses_fresh_colors() -> Result<()> {
    let (mut terminal, dark) = first_editor_return()?;
    let returned = terminal.draft_color().context("missing edited draft")?;
    insta::assert_snapshot!(
        format!("Draft {dark:?} → editor return {returned:?}"),
        @"Draft Rgb(30, 30, 30) → editor return Rgb(244, 244, 244)"
    );

    // An Enter decoded before the editor starts must never submit its result.
    terminal.output.clear();
    terminal.write_input(b"\x07")?;
    terminal.wait_for_palette(|t| contains_bytes(&t.output, b"\x1b[c"))?;
    terminal.write_input(b"\r\x1b[?1;2c")?;
    terminal.wait_for_palette(|t| contains_bytes(&t.output, QUERY))?;
    terminal.write_input(&[WHITE, RESET, b"-kept"].concat())?;
    terminal.wait_for_screen("λ edited-kept")?;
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
    let (mut terminal, _) = first_editor_return()?;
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

    terminal.output.clear();
    terminal.write_input(b"\x15\x1b[99;5u")?;
    terminal.wait_for_palette(|t| contains_bytes(&t.output, b"\x1b[?30000$p"))?;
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
