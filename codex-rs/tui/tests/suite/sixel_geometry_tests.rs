#![cfg(test)]
//! Exercise changes in terminal cell dimensions through the TUI image preview.

use super::*;
use std::os::unix::process::CommandExt;

fn start(base_url: Option<&str>, editor: Option<&Path>) -> Result<(PtyCodex, TempDir)> {
    let repo_root = codex_utils_cargo_bin::repo_root()?;
    let home = tempfile::tempdir()?;
    write_test_config_with_bundled_models(home.path(), &repo_root)?;
    if let Some(base_url) = base_url {
        let config_path = home.path().join("config.toml");
        let config = std::fs::read_to_string(&config_path)?;
        std::fs::write(
            config_path,
            format!(
                "{config}\n[model_providers.test]\nname = \"Mock\"\nbase_url = \"{base_url}/v1\"\nwire_api = \"responses\"\nrequires_openai_auth = false\nsupports_websockets = false\n"
            ),
        )?;
    }
    let fixture = tempfile::tempdir()?;
    let image_path = fixture.path().join("sixel-check.png");
    image::RgbaImage::from_pixel(32, 24, image::Rgba([255, 0, 0, 255])).save(&image_path)?;
    let codex = codex_utils_cargo_bin::cargo_bin("codex-tui")
        .or_else(|_| codex_utils_cargo_bin::cargo_bin("codex"))?;
    let mut command = Command::new(codex);
    command
        .env("TERM_PROGRAM", "WindowsTerminal")
        .env_remove("KITTY_WINDOW_ID")
        .env_remove("WEZTERM_EXECUTABLE")
        .env_remove("WEZTERM_VERSION")
        .env_remove("ZELLIJ")
        .env_remove("ZELLIJ_SESSION_NAME")
        .env_remove("ZELLIJ_VERSION");
    // Crossterm asks /dev/tty for pixel dimensions. Make the PTY we
    // resize below the child's controlling terminal, even in an interactive test.
    // SAFETY: stdin refers to the slave at pre-exec. The calls only set
    // the child's session and controlling terminal.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1
                || libc::ioctl(libc::STDIN_FILENO, libc::TIOCSCTTY as _, 0) == -1
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let terminal = PtyCodex::start_command(
        command,
        &repo_root,
        home,
        &[
            "--no-daemon",
            "-c",
            if base_url.is_some() {
                "model_provider=\"test\""
            } else {
                "model_provider=\"openai\""
            },
            "-c",
            "tui.animations=false",
            "-c",
            "tui.disable_paste_burst=true",
        ],
        editor,
    )?;
    Ok((terminal, fixture))
}

fn wait_for_bytes(terminal: &mut PtyCodex, start: usize, bytes: &[u8]) -> Result<()> {
    let deadline = Instant::now() + STARTUP_TIMEOUT;
    while !contains_bytes(&terminal.output[start..], bytes) {
        ensure!(
            Instant::now() < deadline,
            "missing {bytes:?}; screen:\n{}",
            terminal.screen_contents()
        );
        terminal.read_output(Duration::from_millis(/*millis*/ 20))?;
        terminal.answer_startup_queries()?;
        terminal.ensure_running()?;
    }
    Ok(())
}

async fn open_preview_without_dimensions() -> Result<(PtyCodex, TempDir)> {
    use core_test_support::responses;
    use wiremock::matchers::body_string_contains;
    let server = responses::start_mock_server().await;
    let (mut terminal, fixture) = start(Some(&server.uri()), /*editor*/ None)?;
    let path = fixture.path().join("sixel-check.png");
    // Automatic title generation can race the visible turn for the first response.
    let _title = responses::mount_sse_once_match(
        &server,
        body_string_contains(r#"\"thread_source\":\"thread_title\""#),
        responses::sse(vec![
            responses::ev_assistant_message("title", r#"{"title":"Image preview test"}"#),
            responses::ev_completed("title-response"),
        ]),
    )
    .await;
    let _response = responses::mount_sse_once_match(
        &server,
        body_string_contains(r#"\"thread_source\":\"user\""#),
        responses::sse(vec![
            responses::ev_assistant_message(
                "image",
                &format!("Open [sixel-check.png]({})", path.display()),
            ),
            responses::ev_completed("done"),
        ]),
    )
    .await;
    terminal.wait_for_screen("Ask Codex to do anything")?;
    terminal.wait_for_screen("GPT-5.6 Terra")?;
    terminal.write_input(b"Show the local PNG link\r")?;
    terminal.wait_for_screen("sixel-check.png")?;
    let screen = terminal.screen_contents();
    let (row, line) = screen
        .lines()
        .enumerate()
        .find(|(_, line)| line.contains("sixel-check.png"))
        .context("missing PNG link")?;
    let column = line
        .find("sixel-check.png")
        .context("missing link column")?
        + 1;
    let row = row + 1;
    terminal.write_input(format!("\x1b[<0;{column};{row}M\x1b[<0;{column};{row}m").as_bytes())?;
    // The click must open the image tab even before the PTY reports pixel dimensions.
    terminal.wait_for_screen("PNG · 32 × 24")?;
    terminal.wait_for_screen("Image preview unavailable")?;
    assert!(!contains_bytes(&terminal.output, b"\x1bP9;1;0q"));
    let composer_row = terminal
        .screen_contents()
        .lines()
        .enumerate()
        .filter(|(_, line)| line.trim_start().starts_with('›'))
        .map(|(row, _)| row)
        .last()
        .context("missing composer")?
        + 1;
    terminal
        .write_input(format!("\x1b[<0;3;{composer_row}M\x1b[<0;3;{composer_row}m").as_bytes())?;
    terminal.write_input(b"palette-")?;
    terminal.wait_for_screen("palette-")?;
    Ok((terminal, fixture))
}

fn paste_into_preview(terminal: &mut PtyCodex) -> Result<()> {
    terminal.write_input(b"\x1b[200~draft\x1b[201~")?;
    terminal.wait_for_screen("palette-draft")?;
    insta::assert_snapshot!(
        "late_sixel_geometry",
        terminal
            .screen_contents()
            .lines()
            .filter(|line| line.contains("palette-draft") || line.contains("PNG ·"))
            .map(str::trim_end)
            .collect::<Vec<_>>()
            .join("\n")
    );
    Ok(())
}

fn resize(
    terminal: &PtyCodex,
    (columns, rows): (u16, u16),
    (cell_width, cell_height): (u16, u16),
) -> Result<()> {
    let size = libc::winsize {
        ws_row: rows,
        ws_col: columns,
        ws_xpixel: columns * cell_width,
        ws_ypixel: rows * cell_height,
    };
    // SAFETY: the owned PTY descriptor and initialized window size are valid for ioctl.
    ensure!(
        unsafe { libc::ioctl(terminal.slave.as_raw_fd(), libc::TIOCSWINSZ, &size) } == 0,
        "resize failed"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn os_cell_size_repaints_sixel_and_preserves_the_draft() -> Result<()> {
    let (mut terminal, _fixture) = open_preview_without_dimensions().await?;
    let before_size = terminal.output.len();
    resize(&terminal, (120, 31), (10, 20))?;
    wait_for_bytes(&mut terminal, before_size, b"\x1bP9;1;0q")?;
    paste_into_preview(&mut terminal)?;

    // Zoom changes pixels independently of the number of rows and columns.
    resize(&terminal, (120, 31), (0, 0))?;
    terminal.wait_for_screen("Image preview unavailable")?;
    let before_pixels = terminal.output.len();
    resize(&terminal, (120, 31), (12, 24))?;
    wait_for_bytes(&mut terminal, before_pixels, b"\x1bP9;1;0q")?;
    terminal.write_input(b"-kept")?;
    terminal.wait_for_screen("palette-draft-kept")?;
    Ok(())
}
