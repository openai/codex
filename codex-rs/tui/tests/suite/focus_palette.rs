use std::fs::File;
use std::io::Read;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::fd::FromRawFd;
use std::os::fd::OwnedFd;
use std::path::Path;
use std::process::Child;
use std::process::Command;
use std::time::Duration;
use std::time::Instant;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use anyhow::ensure;
use codex_model_provider_info::OPENAI_PROVIDER_ID;
use codex_state::SqliteConfig;
use codex_state::StateRuntime;
use pretty_assertions::assert_eq;
use tempfile::TempDir;

// Full startup continues after the composer first appears and can be slower under Rosetta in CI.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(/*secs*/ 30);
const FOCUS_INPUT_TIMEOUT: Duration = Duration::from_secs(/*secs*/ 5);
const FOCUS_PROBE_INPUT: &str = "focus-palette-24527";

#[path = "external_editor_tests.rs"]
mod external_editor;
#[path = "gov_cloud_guidance_tests.rs"]
mod gov_cloud_guidance;
#[path = "job_control_tests.rs"]
mod job_control;
#[path = "live_palette_tests.rs"]
mod live_palette;
#[path = "oss_startup_tests.rs"]
mod oss_startup;
#[path = "sixel_geometry_tests.rs"]
mod sixel_geometry;
#[path = "startup_color_replay_tests.rs"]
mod startup_color_replay;
#[path = "startup_idle_escape_tests.rs"]
mod startup_idle_escape;
#[path = "tui_mode_picker_tests.rs"]
mod tui_mode_picker;

#[test]
fn startup_finishes_when_launcher_restores_blocking_input() -> Result<()> {
    let repo_root = codex_utils_cargo_bin::repo_root()?;
    let codex_home = tempfile::tempdir()?;
    write_test_config(codex_home.path(), &repo_root)?;
    let mut terminal = PtyCodex::start(&repo_root, codex_home, &[])?;

    let deadline = Instant::now() + STARTUP_TIMEOUT;
    while !contains_bytes(&terminal.output, b"\x1b[6n") {
        terminal.ensure_running()?;
        ensure!(Instant::now() < deadline, "missing startup cursor query");
        terminal.read_output(Duration::from_millis(/*millis*/ 50))?;
    }

    // The launcher shares stdin's file status flags. Answer only the cursor query
    // so the probe must time out after reading the reply without another keystroke.
    let fd = terminal.slave.as_raw_fd();
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags == -1 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags & !libc::O_NONBLOCK) } == -1 {
        return Err(std::io::Error::last_os_error().into());
    }
    terminal.write_input(b"\x1b[1;1R")?;
    while !terminal.screen_contains("OpenAI Codex") {
        terminal.ensure_running()?;
        ensure!(Instant::now() < deadline, "startup hung on blocking input");
        terminal.read_output(Duration::from_millis(/*millis*/ 50))?;
    }
    Ok(())
}

#[test]
fn focus_gained_with_unanswered_palette_queries_preserves_immediate_input() -> Result<()> {
    let repo_root = codex_utils_cargo_bin::repo_root()?;
    let codex_home = tempfile::tempdir()?;
    write_test_config(codex_home.path(), &repo_root)?;

    let mut terminal = PtyCodex::start(&repo_root, codex_home, &["--no-alt-screen"])?;
    terminal.wait_for_startup()?;

    let startup_output_len = terminal.output.len();
    let focus_started = Instant::now();
    terminal.write_input(format!("\u{1b}[I{FOCUS_PROBE_INPUT}").as_bytes())?;
    terminal.wait_for_focus_input(FOCUS_PROBE_INPUT, focus_started, startup_output_len)?;

    let delayed_input = format!("{FOCUS_PROBE_INPUT}-delayed");
    let delayed_focus_started = Instant::now();
    terminal.write_input(b"\x1b[I")?;
    terminal.read_output(Duration::from_millis(/*millis*/ 20))?;
    terminal.write_input(delayed_input.as_bytes())?;
    terminal.wait_for_focus_input(&delayed_input, delayed_focus_started, startup_output_len)?;

    Ok(())
}

/// Switching away from a settled composer should leave both terminal modes quiet.
#[test]
fn idle_focus_loss_does_not_write_to_the_terminal() -> Result<()> {
    let workspace = tempfile::tempdir()?;
    let quiet_period = Duration::from_secs(/*secs*/ 1);

    for fullscreen in [false, true] {
        let codex_home = tempfile::tempdir()?;
        write_test_config(codex_home.path(), workspace.path())?;
        let mut args = vec![
            "--no-daemon",
            "-c",
            "tui.animations=false",
            "-c",
            "check_for_update_on_startup=false",
            "-c",
            "openai_base_url=\"http://127.0.0.1:9/v1\"",
        ];
        if !fullscreen {
            args.push("--no-alt-screen");
        }
        let mut terminal = PtyCodex::start(workspace.path(), codex_home, &args)?;
        terminal.wait_for_startup()?;
        terminal.wait_for_screen("GPT-5.6 Terra")?;
        assert_eq!(terminal.parser.screen().alternate_screen(), fullscreen);

        let deadline = Instant::now() + STARTUP_TIMEOUT;
        let before_focus_loss = loop {
            let output_len = terminal.output.len();
            terminal.read_output(quiet_period)?;
            terminal.ensure_running()?;
            if terminal.output.len() == output_len {
                break output_len;
            }
            ensure!(Instant::now() < deadline, "startup output did not settle");
        };

        terminal.write_input(b"\x1b[O")?;
        terminal.read_output(quiet_period)?;
        terminal.ensure_running()?;
        assert_eq!(
            &terminal.output[before_focus_loss..],
            b"",
            "idle focus loss wrote terminal output with fullscreen={fullscreen}"
        );

        let focus_started = Instant::now();
        terminal.write_input(format!("\x1b[I{FOCUS_PROBE_INPUT}").as_bytes())?;
        terminal.wait_for_focus_input(FOCUS_PROBE_INPUT, focus_started, before_focus_loss)?;
    }

    Ok(())
}

#[cfg(target_os = "macos")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interactive_startup_honors_codex_home_symlink_opt_out() -> Result<()> {
    use core_test_support::responses;
    use wiremock::matchers::body_string_contains;

    core_test_support::skip_if_sandbox!(Ok(()));
    let workspace = tempfile::tempdir()?;
    let workspace_path = workspace.path().canonicalize()?;
    let codex_home = tempfile::tempdir()?;
    let target = tempfile::tempdir()?;
    let visualizations = codex_home.path().join("visualizations");
    std::os::unix::fs::symlink(target.path(), &visualizations)?;
    write_test_config(codex_home.path(), &workspace_path)?;

    let server = responses::start_mock_server().await;
    // Automatic thread-title requests must not consume the tool responses.
    let _title_mock = responses::mount_sse_once_match(
        &server,
        body_string_contains(r#"\"thread_source\":\"system\""#),
        responses::sse(vec![
            responses::ev_assistant_message("title", r#"{"title":"Symlink probe"}"#),
            responses::ev_completed("title"),
        ]),
    )
    .await;
    let _write_mock = responses::mount_sse_once_match(
        &server,
        body_string_contains(r#"\"thread_source\":\"user\""#),
        responses::sse(vec![
            responses::ev_exec_command_call_with_args(
                "write",
                &serde_json::json!({
                    "cmd": "printf ready > ready.txt",
                    "workdir": visualizations,
                    "shell": "/bin/sh",
                    "login": false,
                }),
            ),
            responses::ev_completed("startup"),
        ]),
    )
    .await;
    let completion_mock = responses::mount_sse_once_match(
        &server,
        body_string_contains(r#"\"thread_source\":\"user\""#),
        responses::sse(vec![
            responses::ev_assistant_message("ready", "symlink-opt-out-ready"),
            responses::ev_completed("complete"),
        ]),
    )
    .await;
    let base_url = server.uri();
    let visualizations = toml::Value::String(visualizations.display().to_string());
    let config_path = codex_home.path().join("config.toml");
    let config = std::fs::read_to_string(&config_path)?;
    std::fs::write(
        config_path,
        format!(
            "allow_symlinked_codex_home = true\n\
             sandbox_mode = \"workspace-write\"\n\
             approval_policy = \"never\"\n\
             {config}\n\
             [sandbox_workspace_write]\nwritable_roots = [{visualizations}]\n\
             [model_providers.test]\nname = \"Mock\"\n\
             base_url = \"{base_url}/v1\"\nwire_api = \"responses\"\n\
             requires_openai_auth = false\nsupports_websockets = false\n"
        ),
    )?;

    // A fresh home has no daemon. Writing through the link exercises the embedded server's
    // local executor and its sandbox policy.
    let mut terminal = PtyCodex::start(
        &workspace_path,
        codex_home,
        &[
            "--no-alt-screen",
            "-c",
            "model_provider=\"test\"",
            "Write ready.txt",
        ],
    )?;
    terminal.wait_for_startup()?;
    let deadline = Instant::now() + STARTUP_TIMEOUT;
    while Instant::now() < deadline {
        terminal.read_output(Duration::from_millis(/*millis*/ 50))?;
        if terminal.screen_contains("symlink-opt-out-ready") {
            let tool_output = completion_mock
                .function_call_output_text("write")
                .context("missing symlink write tool output")?;
            ensure!(
                tool_output.contains("Process exited with code 0"),
                "{tool_output}"
            );
            assert_eq!(std::fs::read(target.path().join("ready.txt"))?, b"ready");
            return Ok(());
        }
        if terminal.child.try_wait()?.is_some() {
            break;
        }
    }
    bail!(
        "interactive startup did not honor the symlink opt-out; screen:\n{}",
        terminal.screen_contents(),
    );
}

#[test]
fn default_owned_screen_entry_paints_before_sync_ends_and_exit_clears_inline_draft() -> Result<()> {
    let repo_root = codex_utils_cargo_bin::repo_root()?;
    let codex_home = tempfile::tempdir()?;
    write_test_config(codex_home.path(), &repo_root)?;
    let mut terminal = PtyCodex::start(&repo_root, codex_home, &[])?;
    terminal.wait_for_startup()?;
    let deadline = Instant::now() + STARTUP_TIMEOUT;
    while !terminal.parser.screen().alternate_screen() && Instant::now() < deadline {
        terminal.read_output(Duration::from_millis(/*millis*/ 50))?;
        terminal.answer_startup_queries()?;
        terminal.ensure_running()?;
    }
    ensure!(
        terminal.parser.screen().alternate_screen(),
        "owned screen did not open"
    );
    terminal.wait_for_screen("GPT-5.6 Terra")?;
    ensure!(
        terminal.parser.screen().alternate_screen(),
        "fullscreen did not survive application startup"
    );
    let enter_alt = b"\x1b[?1049h";
    let begin_sync = b"\x1b[?2026h";
    let end_sync = b"\x1b[?2026l";
    let entry = terminal
        .output
        .windows(enter_alt.len())
        .position(|bytes| bytes == enter_alt)
        .context("missing owned-screen entry")?;
    let begin = terminal.output[..entry]
        .windows(begin_sync.len())
        .rposition(|bytes| bytes == begin_sync)
        .context("missing synchronized update before owned-screen entry")?;
    ensure!(
        !terminal.output[begin..entry]
            .windows(end_sync.len())
            .any(|bytes| bytes == end_sync),
        "owned-screen entry happened outside a synchronized update"
    );
    let end = entry
        + terminal.output[entry..]
            .windows(end_sync.len())
            .position(|bytes| bytes == end_sync)
            .context("missing synchronized update end after owned-screen entry")?;
    let (rows, cols) = terminal.parser.screen().size();
    let mut first_frame = vt100::Parser::new(rows, cols, /*scrollback_len*/ 0);
    first_frame.process(&terminal.output[..end]);
    let first_contents = first_frame.screen().contents();
    ensure!(
        first_contents.contains("OpenAI Codex")
            && first_contents.contains("Ask Codex to do anything"),
        "owned-screen synchronization ended before its first complete loading frame:\n{first_contents}"
    );
    let composer_row = first_contents
        .lines()
        .position(|line| line.contains("Ask Codex to do anything"))
        .context("missing composer in first owned-screen frame")?;
    assert_eq!(
        (
            first_contents.matches("Ask Codex to do anything").count(),
            first_frame.screen().cursor_position(),
            first_frame.screen().hide_cursor(),
        ),
        (1, (u16::try_from(composer_row)?, 2), false),
        "first owned-screen frame must contain one composer with its visible cursor"
    );
    terminal.write_input(b"\x1b[99;5u")?;
    check_exit_reports(&mut terminal, b"\x1b[c", b"\x1b[?1;2c")
}

#[test]
fn quit_drains_mouse_reports_when_startup_da1_is_late() -> Result<()> {
    let repo_root = codex_utils_cargo_bin::repo_root()?;
    let codex_home = tempfile::tempdir()?;
    write_test_config(codex_home.path(), &repo_root)?;
    let mut terminal = PtyCodex::start(&repo_root, codex_home, &[])?;
    // Withhold the startup DA1 until the TUI has entered the alternate screen.
    terminal.keyboard_answered = true;
    terminal.wait_for_screen("GPT-5.6 Terra")?;
    // The popup can show "exit Codex" after just /q. Paste the whole command as one
    // event so Enter cannot arrive while the remaining keys are buffered.
    terminal.write_input(b"\x1b[?1;2c\x1b[200~/quit\x1b[201~")?;
    terminal.wait_for_screen("exit Codex")?;
    terminal.write_input(b"\r")?;
    check_exit_reports(&mut terminal, b"\x1b[5n", b"\x1b[0n")
}

fn check_exit_reports(terminal: &mut PtyCodex, query: &[u8], reply: &[u8]) -> Result<()> {
    let deadline = Instant::now() + STARTUP_TIMEOUT;
    terminal.wait_for_exit_query(query, deadline)?;
    assert_eq!(
        terminal.parser.screen().mouse_protocol_mode(),
        vt100::MouseProtocolMode::None
    );
    // Make either reply straddle the first 1 KiB of in-flight input.
    let mut reports = b"\x1b[<51;23;56M".repeat(85);
    reports.push(b'x');
    reports.extend_from_slice(reply);
    terminal.write_input(&reports)?;
    loop {
        terminal.read_output(Duration::from_millis(/*millis*/ 50))?;
        if let Some(status) = terminal.child.try_wait()? {
            ensure!(status.success(), "owned screen exited with {status}");
            break;
        }
        ensure!(
            Instant::now() < deadline,
            "owned screen did not exit; screen:\n{}",
            terminal.screen_contents()
        );
    }
    terminal.read_output(Duration::ZERO)?;
    ensure!(
        !contains_bytes(&terminal.output, b"\x1b[0 q"),
        "default session reset the host cursor shape"
    );
    terminal.write_input(b"shell\n")?;
    let mut shell_input = [0; 6];
    terminal.slave.read_exact(&mut shell_input)?;
    assert_eq!(&shell_input, b"shell\n");
    ensure!(
        !terminal.parser.screen().alternate_screen(),
        "alternate screen was not restored"
    );
    ensure!(
        !terminal
            .screen_contents()
            .contains("Ask Codex to do anything"),
        "owned-screen exit left the inline composer visible"
    );
    Ok(())
}

#[test]
fn fullscreen_transcript_can_opt_out_to_terminal_scrollback() -> Result<()> {
    let repo_root = codex_utils_cargo_bin::repo_root()?;
    let codex_home = tempfile::tempdir()?;
    write_test_config(codex_home.path(), &repo_root)?;
    let mut terminal = PtyCodex::start(
        &repo_root,
        codex_home,
        &["-c", "tui.fullscreen_transcript=false"],
    )?;
    terminal.wait_for_startup()?;
    terminal.wait_for_screen("GPT-5.6 Terra")?;
    ensure!(
        !terminal
            .output
            .windows(b"\x1b[?1049h".len())
            .any(|bytes| bytes == b"\x1b[?1049h"),
        "fullscreen opt-out entered the alternate screen"
    );
    ensure!(
        !contains_bytes(&terminal.output, b"\x1b[0 q"),
        "scrollback composer reset the host cursor shape"
    );
    Ok(())
}

pub(super) struct PtyCodex {
    master: File,
    slave: File,
    child: Child,
    parser: vt100::Parser,
    pub(super) output: Vec<u8>,
    cursor_answered: bool,
    palette_answered: bool,
    keyboard_answered: bool,
    answer_handoff_queries: bool,
    _codex_home: TempDir,
}

impl PtyCodex {
    pub(super) fn start(
        repo_root: &Path,
        codex_home: TempDir,
        extra_args: &[&str],
    ) -> Result<Self> {
        let codex = codex_utils_cargo_bin::cargo_bin("codex-tui")
            .or_else(|_| codex_utils_cargo_bin::cargo_bin("codex"))?;
        Self::start_binary(
            &codex, repo_root, codex_home, extra_args, /*editor*/ None,
        )
    }

    /// Include the CLI dispatch futures when testing production stack headroom.
    pub(super) fn start_cli(
        repo_root: &Path,
        codex_home: TempDir,
        extra_args: &[&str],
    ) -> Result<Self> {
        let codex = codex_utils_cargo_bin::cargo_bin("codex")
            .context("build codex-cli and set CARGO_BIN_EXE_codex to its executable")?;
        Self::start_binary(
            &codex, repo_root, codex_home, extra_args, /*editor*/ None,
        )
    }

    fn start_binary(
        codex: &Path,
        repo_root: &Path,
        codex_home: TempDir,
        extra_args: &[&str],
        editor: Option<&Path>,
    ) -> Result<Self> {
        let mut command = Command::new(codex);
        command.env("TERM_PROGRAM", "kitty");
        Self::start_command(command, repo_root, codex_home, extra_args, editor)
    }

    fn start_command(
        mut command: Command,
        repo_root: &Path,
        codex_home: TempDir,
        extra_args: &[&str],
        editor: Option<&Path>,
    ) -> Result<Self> {
        let mut master_fd = -1;
        let mut slave_fd = -1;
        let mut window_size = libc::winsize {
            ws_row: 32,
            ws_col: 120,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };

        // SAFETY: `openpty` initializes both file descriptors on success, and the supplied window
        // size remains valid for the duration of the call.
        let result = unsafe {
            libc::openpty(
                &mut master_fd,
                &mut slave_fd,
                /*name*/ std::ptr::null_mut(),
                /*termp*/ std::ptr::null_mut(),
                &raw mut window_size,
            )
        };
        if result == -1 {
            return Err(std::io::Error::last_os_error()).context("open focus-test pseudo-terminal");
        }

        // SAFETY: a successful `openpty` transfers ownership of both unique file descriptors.
        let master = File::from(unsafe { OwnedFd::from_raw_fd(master_fd) });
        // SAFETY: `slave_fd` is the second unique descriptor initialized by `openpty`.
        let slave = File::from(unsafe { OwnedFd::from_raw_fd(slave_fd) });
        let stdin = slave.try_clone().context("clone pseudo-terminal stdin")?;
        let stdout = slave.try_clone().context("clone pseudo-terminal stdout")?;

        if let Some(editor) = editor {
            command.env("VISUAL", editor);
        }
        let child = command
            .args(extra_args)
            .arg("-C")
            .arg(repo_root)
            .env("TERM", "xterm-256color")
            // This PTY answers its own capability probes; it is not inside the caller's mux.
            .env_remove("TMUX")
            .env_remove("TMUX_PANE")
            .env_remove("STY")
            .env_remove("SSH_TTY")
            .env_remove("SSH_CONNECTION")
            .env_remove("ZELLIJ")
            .env_remove("ZELLIJ_SESSION_NAME")
            .env_remove("ZELLIJ_VERSION")
            .env_remove("NO_COLOR")
            .env("COLORTERM", "truecolor")
            .env_remove("VTE_VERSION")
            .env_remove("TERM_PROGRAM_VERSION")
            // This synthetic terminal supports enhanced keys, regardless of the host policy.
            .env("CODEX_TUI_DISABLE_KEYBOARD_ENHANCEMENT", "0")
            // Exercise the fixture's login state even on hosts configured with workload identity.
            .env_remove(codex_protocol::shell_environment::OPENAI_FEDERATION_RULE_ID_ENV_VAR)
            .env_remove(codex_protocol::shell_environment::OPENAI_IDENTITY_TOKEN_FILE_ENV_VAR)
            .env("OPENAI_API_KEY", "focus-palette-test")
            .env("CODEX_HOME", codex_home.path())
            .env_remove(codex_state::SQLITE_HOME_ENV)
            .stdin(stdin)
            .stdout(stdout)
            .stderr(slave.try_clone()?)
            .spawn()
            .context("start Codex in focus-test pseudo-terminal")?;

        Ok(Self {
            master,
            slave,
            child,
            parser: vt100::Parser::new(
                /*rows*/ 32, /*cols*/ 120, /*scrollback_len*/ 0,
            ),
            output: Vec::new(),
            cursor_answered: false,
            palette_answered: false,
            keyboard_answered: false,
            answer_handoff_queries: false,
            _codex_home: codex_home,
        })
    }

    pub(super) fn wait_for_startup(&mut self) -> Result<()> {
        let deadline = Instant::now() + STARTUP_TIMEOUT;
        while Instant::now() < deadline {
            self.read_output(Duration::from_millis(/*millis*/ 50))?;
            self.answer_startup_queries()?;

            if self.palette_answered && self.screen_contains("OpenAI Codex") {
                return Ok(());
            }

            if let Some(status) = self.child.try_wait()? {
                bail!(
                    "Codex exited before the focus test started ({status}); screen:\n{}",
                    self.screen_contents(),
                );
            }
        }

        bail!(
            "Codex did not initialize within {:?}; screen:\n{}",
            STARTUP_TIMEOUT,
            self.screen_contents(),
        );
    }

    fn wait_for_focus_input(
        &mut self,
        input: &str,
        focus_started: Instant,
        startup_output_len: usize,
    ) -> Result<()> {
        while focus_started.elapsed() < FOCUS_INPUT_TIMEOUT {
            self.read_output(Duration::from_millis(/*millis*/ 20))?;
            let focus_output = &self.output[startup_output_len..];
            ensure!(
                !contains_bytes(focus_output, b"\x1b]10;?")
                    && !contains_bytes(focus_output, b"\x1b]11;?"),
                "focus regain queried terminal colors after the startup palette was cached",
            );
            if self.screen_contains(input) {
                return Ok(());
            }
        }

        bail!(
            "focus-time palette refresh blocked or discarded {input:?} for more than {:?}; \
             screen:\n{}",
            FOCUS_INPUT_TIMEOUT,
            self.screen_contents(),
        );
    }

    fn answer_startup_queries(&mut self) -> Result<()> {
        if !self.cursor_answered && contains_bytes(&self.output, b"\x1b[6n") {
            self.write_input(b"\x1b[1;1R")?;
            self.cursor_answered = true;
        }

        if !self.keyboard_answered && contains_bytes(&self.output, b"\x1b[c") {
            if contains_bytes(&self.output, b"\x1b[?u") {
                self.write_input(b"\x1b[?7u")?;
            }
            self.write_input(b"\x1b[?1;2c")?;
            self.keyboard_answered = true;
        }

        if !self.palette_answered
            && contains_bytes(&self.output, b"\x1b]10;?")
            && contains_bytes(&self.output, b"\x1b]11;?")
        {
            self.write_input(b"\x1b]10;rgb:ffff/ffff/ffff\x1b\\\x1b]11;rgb:0000/0000/0000\x1b\\")?;
            self.palette_answered = true;
        }

        Ok(())
    }

    pub(super) fn read_output(&mut self, timeout: Duration) -> Result<()> {
        let timeout_ms = timeout.as_millis().min(libc::c_int::MAX as u128) as libc::c_int;
        let mut descriptor = libc::pollfd {
            fd: self.master.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };

        // SAFETY: `descriptor` points to one initialized poll descriptor.
        let ready = unsafe {
            libc::poll(&mut descriptor, /*nfds*/ 1, timeout_ms)
        };
        if ready == -1 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                return Ok(());
            }
            return Err(error).context("poll focus-test pseudo-terminal");
        }
        if ready == 0 || descriptor.revents & libc::POLLIN == 0 {
            return Ok(());
        }

        let mut chunk = [0_u8; 8192];
        let count = self.master.read(&mut chunk)?;
        let start = self.output.len().saturating_sub(2);
        self.output.extend_from_slice(&chunk[..count]);
        self.parser.process(&chunk[..count]);
        if self.answer_handoff_queries && contains_bytes(&self.output[start..], b"\x1b[c") {
            self.write_input(b"\x1b[?1;2c")?;
        }
        Ok(())
    }

    pub(super) fn write_input(&mut self, bytes: &[u8]) -> Result<()> {
        self.master.write_all(bytes)?;
        self.master.flush()?;
        Ok(())
    }

    pub(super) fn screen_contains(&self, text: &str) -> bool {
        self.parser.screen().contents().contains(text)
    }

    pub(super) fn screen_contents(&self) -> String {
        self.parser.screen().contents()
    }

    fn wait_for_exit(&mut self, deadline: Instant) -> Result<std::process::ExitStatus> {
        while Instant::now() < deadline {
            self.read_output(Duration::from_millis(/*millis*/ 50))?;
            self.answer_startup_queries()?;
            if let Some(status) = self.child.try_wait()? {
                // The final diagnostic may have arrived between read and exit.
                loop {
                    let before = self.output.len();
                    self.read_output(Duration::ZERO)?;
                    if self.output.len() == before {
                        return Ok(status);
                    }
                }
            }
        }
        bail!("Codex did not exit: {}", self.screen_contents())
    }

    fn wait_for_exit_query(&mut self, query: &[u8], deadline: Instant) -> Result<()> {
        let exit_start = self.output.len();
        while !contains_bytes(&self.output[exit_start..], query) {
            self.ensure_running()?;
            ensure!(
                Instant::now() < deadline,
                "missing exit query {query:?}\n{}",
                self.screen_contents()
            );
            self.read_output(Duration::from_millis(/*millis*/ 50))?;
        }
        Ok(())
    }

    pub(super) fn wait_for_screen(&mut self, text: &str) -> Result<()> {
        let deadline = Instant::now() + STARTUP_TIMEOUT;
        while Instant::now() < deadline {
            self.read_output(Duration::from_millis(/*millis*/ 50))?;
            self.answer_startup_queries()?;
            if self.screen_contains(text) {
                return Ok(());
            }
            if let Some(status) = self.child.try_wait()? {
                bail!("Codex exited while waiting for {text:?} ({status})");
            }
        }
        bail!("missing {text:?}; screen:\n{}", self.screen_contents())
    }

    pub(super) fn ensure_running(&mut self) -> Result<()> {
        ensure!(
            self.child.try_wait()?.is_none(),
            "Codex exited unexpectedly; screen:\n{}",
            self.screen_contents()
        );
        Ok(())
    }
}

impl Drop for PtyCodex {
    fn drop(&mut self) {
        let _ = self.child.kill();
        // Darwin waits for a controlling terminal's output to drain when its
        // session leader exits. No reader remains once the fixture is dropped.
        #[cfg(target_os = "macos")]
        // SAFETY: the fixture owns the slave descriptor until after this call.
        let _ = unsafe { libc::tcflush(self.slave.as_raw_fd(), libc::TCOFLUSH) };
        let _ = self.child.wait();
    }
}

fn contains_bytes(buffer: &[u8], needle: &[u8]) -> bool {
    buffer.windows(needle.len()).any(|window| window == needle)
}

// Keep first-run database migrations outside the terminal's response window.
pub(super) async fn prepare_timed_startup(codex_home: &Path, repo_root: &Path) -> Result<()> {
    write_test_config_with_bundled_models(codex_home, repo_root)?;
    let sqlite = SqliteConfig::new_for_testing(codex_home.try_into()?);
    StateRuntime::init(sqlite, OPENAI_PROVIDER_ID.to_owned())
        .await?
        .close()
        .await;

    Ok(())
}

pub(super) fn write_test_config_with_bundled_models(
    codex_home: &Path,
    repo_root: &Path,
) -> Result<()> {
    write_test_config(codex_home, repo_root)?;
    // Model fetches must not delay the startup screens this PTY is waiting for.
    let catalog = codex_home.join("models.json");
    std::fs::write(
        &catalog,
        serde_json::to_vec(&codex_models_manager::bundled_models_response()?)?,
    )?;
    let catalog = serde_json::to_string(&catalog)?;
    let path = codex_home.join("config.toml");
    let config = std::fs::read_to_string(&path)?;
    std::fs::write(path, format!("model_catalog_json = {catalog}\n{config}"))?;
    Ok(())
}

pub(super) fn write_test_config(codex_home: &Path, repo_root: &Path) -> Result<()> {
    let repo_root = repo_root.display();
    let config = format!(
        "model = \"gpt-5.6-terra\"\nmodel_provider = \"openai\"\n\
         suppress_unstable_features_warning = true\nanalytics.enabled = false\n\
         features.daemon_auto_start = false\n\
         notice.model_migrations.\"gpt-5.6-terra\" = \"gpt-6-sol\"\n\n\
         [projects.\"{repo_root}\"]\ntrust_level = \"trusted\"\n"
    );
    std::fs::write(codex_home.join("config.toml"), config)
        .context("write focus-test Codex configuration")?;
    std::fs::write(
        codex_home.join("auth.json"),
        r#"{"OPENAI_API_KEY":"focus-palette-test","tokens":null,"last_refresh":null}"#,
    )
    .context("write focus-test API-key authentication")
}

fn directory_trust_prompt() -> Result<(TempDir, PtyCodex)> {
    let workspace = tempfile::tempdir()?;
    std::fs::create_dir(workspace.path().join(".git"))?;
    std::fs::write(workspace.path().join(".git/HEAD"), "ref: refs/heads/main\n")?;
    let home = tempfile::tempdir()?;
    write_test_config_with_bundled_models(home.path(), home.path())?;
    let mut terminal =
        PtyCodex::start(workspace.path(), home, &["--no-daemon", "--no-alt-screen"])?;
    terminal.wait_for_screen("Trust and continue")?;
    // Wait for the protected prompt to accept fresh input.
    let deadline = Instant::now() + STARTUP_TIMEOUT;
    while !terminal.screen_contains("› 2.") {
        ensure!(
            Instant::now() < deadline,
            "trust prompt did not accept input"
        );
        terminal.ensure_running()?;
        terminal.write_input(b"\x1b[B")?;
        terminal.read_output(Duration::from_millis(/*millis*/ 50))?;
    }
    Ok((workspace, terminal))
}

#[test]
fn ctrl_c_exits_startup_directory_trust() -> Result<()> {
    let (_workspace, mut terminal) = directory_trust_prompt()?;
    let config = terminal._codex_home.path().join("config.toml");
    let before = std::fs::read_to_string(&config)?;
    terminal.write_input(b"\x03")?;
    loop {
        terminal.read_output(Duration::from_millis(/*millis*/ 50))?;
        terminal.answer_startup_queries()?;
        ensure!(!terminal.screen_contains("Agent command center"));
        if let Some(status) = terminal.child.try_wait()? {
            ensure!(status.success(), "Codex exited with {status}");
            terminal.read_output(Duration::ZERO)?;
            ensure!(!terminal.screen_contains("Folder access"));
            assert_eq!(std::fs::read_to_string(config)?, before);
            return Ok(());
        }
    }
}

#[tokio::test]
async fn ctrl_c_interrupts_embedded_storage_reopen_after_trust() -> Result<()> {
    let (_workspace, mut terminal) = directory_trust_prompt()?;
    let storage = tempfile::tempdir()?;
    let sqlite = SqliteConfig::new_for_testing(storage.path().try_into()?);
    // Hold the backfill lease to block the replacement server. Recreating
    // the logs database signals that it has started opening the new store.
    let runtime = StateRuntime::init(sqlite.clone(), OPENAI_PROVIDER_ID.to_owned()).await?;
    ensure!(runtime.try_claim_backfill(/*lease_seconds*/ 60).await?);
    runtime.close().await;
    std::fs::remove_file(sqlite.logs_db_path())?;
    let sqlite_home = serde_json::to_string(storage.path())?;
    std::fs::write(
        terminal._codex_home.path().join("config.toml"),
        format!(
            r#"sqlite_home = {sqlite_home}
model_provider = "fixture"
analytics.enabled = false
[model_providers.fixture]
name = "fixture"
base_url = "http://127.0.0.1:1/v1"
wire_api = "responses"
"#
        ),
    )?;
    terminal.write_input(b"\x1b[A")?;
    terminal.wait_for_screen("› 1.")?;
    terminal.write_input(b"\r")?;
    let deadline = Instant::now() + STARTUP_TIMEOUT;
    while !sqlite.logs_db_path().is_file() {
        ensure!(
            Instant::now() < deadline,
            "embedded server did not reconnect"
        );
        terminal.ensure_running()?;
        terminal.read_output(Duration::from_millis(/*millis*/ 50))?;
        terminal.answer_startup_queries()?;
    }
    terminal.write_input(b"\x03")?;
    let status = terminal.wait_for_exit(deadline)?;
    ensure!(status.success(), "Codex exited with {status}");
    Ok(())
}

#[test]
fn no_daemon_skips_startup_and_discovery() -> Result<()> {
    for running in [false, true] {
        let workspace = tempfile::tempdir()?;
        let home = tempfile::tempdir()?;
        write_test_config_with_bundled_models(home.path(), workspace.path())?;
        let config = home.path().join("config.toml");
        let contents = std::fs::read_to_string(&config)?;
        std::fs::write(
            config,
            contents.replace(
                "features.daemon_auto_start = false\n",
                "tui.status_line = ['thread-id', 'run-state']\n",
            ),
        )?;
        let socket_path = codex_app_server_client::app_server_control_socket_path(home.path())?;
        std::fs::create_dir_all(socket_path.as_path().parent().unwrap())?;
        let listener = if running {
            let listener = std::os::unix::net::UnixListener::bind(socket_path.as_path())?;
            listener.set_nonblocking(true)?;
            Some(listener)
        } else {
            None
        };
        let mut terminal = PtyCodex::start(workspace.path(), home, &["--no-daemon"])?;
        terminal.wait_for_startup()?;
        // Wait for the thread ID beside Ready so attachment cannot dismiss /status.
        terminal.wait_for_screen(" · Ready")?;
        terminal.write_input(b"\x1b[200~/status\x1b[201~")?;
        terminal.wait_for_screen("/status")?;
        terminal.write_input(b"\r")?;
        terminal.wait_for_screen("Model:")?;
        ensure!(
            !terminal
                ._codex_home
                .path()
                .join("app-server-daemon")
                .exists()
        );
        if let Some(listener) = listener {
            assert_eq!(
                listener.accept().unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock
            );
        }
        ensure!(
            !String::from_utf8_lossy(&terminal.output)
                .contains("Running without the shared background server")
        );
    }
    Ok(())
}

#[test]
fn resume_shows_loading_until_connection_fails() -> Result<()> {
    let workspace = tempfile::tempdir()?;
    let home = tempfile::tempdir_in("/tmp")?;
    write_test_config(home.path(), workspace.path())?;
    let socket = home.path().join("server.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket)?;
    let endpoint = format!("unix://{}", socket.display());
    let mut terminal = PtyCodex::start_cli(
        workspace.path(),
        home,
        &["resume", "--no-alt-screen", "--remote", &endpoint],
    )?;
    terminal.wait_for_screen("Loading sessions…")?;
    insta::assert_snapshot!(terminal.screen_contents(), @"Loading sessions…");
    drop(listener);
    ensure!(!terminal.child.wait()?.success());
    terminal.wait_for_screen("Error:")?;
    ensure!(terminal.screen_contents().starts_with("Error:"));
    Ok(())
}

#[test]
fn auto_daemon_start_failure_exits_with_manual_fallback_hint() -> Result<()> {
    let workspace = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    write_test_config(home.path(), workspace.path())?;
    let config = home.path().join("config.toml");
    let contents = std::fs::read_to_string(&config)?;
    std::fs::write(
        config,
        contents.replace("features.daemon_auto_start = false\n", ""),
    )?;
    // An incomplete selected package must fail without installing a replacement.
    std::fs::create_dir_all(home.path().join("packages/app-server-daemon/current"))?;
    let mut terminal = PtyCodex::start(
        workspace.path(),
        home,
        &[
            "--not-so-yolo",
            "-c",
            "features.api_key_model_discovery=true",
            "-c",
            "suppress_unstable_features_warning=true",
        ],
    )?;
    let deadline = Instant::now() + STARTUP_TIMEOUT;
    while Instant::now() < deadline {
        terminal.read_output(Duration::from_millis(/*millis*/ 50))?;
        terminal.answer_startup_queries()?;
        if let Some(status) = terminal.child.try_wait()? {
            ensure!(!status.success());
            let output = String::from_utf8_lossy(&terminal.output);
            let failure = &output[output.find("Error:").context("missing fatal error")?..];
            let failure = codex_ansi_escape::ansi_escape(failure)
                .to_string()
                .replace(
                    terminal
                        ._codex_home
                        .path()
                        .canonicalize()?
                        .to_string_lossy()
                        .as_ref(),
                    "[CODEX_HOME]",
                )
                .replace(
                    terminal._codex_home.path().to_string_lossy().as_ref(),
                    "[CODEX_HOME]",
                )
                .replace('\r', "");
            insta::assert_snapshot!("daemon_auto_start_failure", failure.trim());
            return Ok(());
        }
    }
    bail!("auto-start did not fail: {}", terminal.screen_contents())
}
