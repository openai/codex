use std::collections::HashMap;
use std::path::Path;

use pretty_assertions::assert_eq;

use crate::ProcessDriver;
use crate::ProcessSignal;
use crate::SpawnedProcess;
use crate::TerminalSize;
use crate::combine_output_receivers;
use crate::spawn_from_driver;
use crate::spawn_pipe_process;
use crate::spawn_pipe_process_no_stdin;
use crate::spawn_pty_process;

#[cfg(windows)]
#[path = "windows_tests.rs"]
mod windows_tests;

pub(super) fn find_python() -> Option<String> {
    for candidate in ["python3", "python"] {
        if let Ok(output) = std::process::Command::new(candidate)
            .args(["-c", "import sys; print(sys.executable)"])
            .env("PYTHONIOENCODING", "utf-8")
            .output()
            && output.status.success()
        {
            return Some(String::from_utf8(output.stdout).ok()?.trim().to_owned());
        }
    }
    None
}

fn setsid_available() -> bool {
    if cfg!(windows) {
        return false;
    }
    std::process::Command::new("setsid")
        .arg("true")
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

fn shell_command(program: &str) -> (String, Vec<String>) {
    if cfg!(windows) {
        let cmd = std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".to_string());
        (cmd, vec!["/C".to_string(), program.to_string()])
    } else {
        (
            "/bin/sh".to_string(),
            vec!["-c".to_string(), program.to_string()],
        )
    }
}

fn echo_sleep_command(marker: &str) -> String {
    if cfg!(windows) {
        format!("echo {marker} & ping -n 2 127.0.0.1 > NUL")
    } else {
        format!("echo {marker}; sleep 0.05")
    }
}

fn split_stdout_stderr_command() -> String {
    if cfg!(windows) {
        // Keep this in cmd.exe syntax so the test does not depend on a runner-local
        // PowerShell/Python setup just to produce deterministic split output.
        "(echo split-out)&(>&2 echo split-err)".to_string()
    } else {
        "printf 'split-out\\n'; printf 'split-err\\n' >&2".to_string()
    }
}

async fn collect_split_output(mut output_rx: tokio::sync::mpsc::Receiver<Vec<u8>>) -> Vec<u8> {
    let mut collected = Vec::new();
    while let Some(chunk) = output_rx.recv().await {
        collected.extend_from_slice(&chunk);
    }
    collected
}

fn combine_spawned_output(
    spawned: SpawnedProcess,
) -> (
    crate::ProcessHandle,
    tokio::sync::broadcast::Receiver<Vec<u8>>,
    tokio::sync::oneshot::Receiver<i32>,
) {
    let SpawnedProcess {
        session,
        stdout_rx,
        stderr_rx,
        exit_rx,
    } = spawned;
    (
        session,
        combine_output_receivers(stdout_rx, stderr_rx),
        exit_rx,
    )
}

async fn collect_output_until_exit(
    mut output_rx: tokio::sync::broadcast::Receiver<Vec<u8>>,
    exit_rx: tokio::sync::oneshot::Receiver<i32>,
    timeout_ms: u64,
) -> (Vec<u8>, i32) {
    let mut collected = Vec::new();
    let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_millis(timeout_ms);
    tokio::pin!(exit_rx);

    loop {
        tokio::select! {
            res = output_rx.recv() => {
                if let Ok(chunk) = res {
                    collected.extend_from_slice(&chunk);
                }
            }
            res = &mut exit_rx => {
                let code = res.unwrap_or(-1);
                // On Windows (ConPTY in particular), it's possible to observe the exit notification
                // before the final bytes are drained from the PTY reader thread. Drain for a brief
                // "quiet" window to make output assertions deterministic.
                let (quiet_ms, max_ms) = if cfg!(windows) { (200, 2_000) } else { (50, 500) };
                let quiet = tokio::time::Duration::from_millis(quiet_ms);
                let max_deadline =
                    tokio::time::Instant::now() + tokio::time::Duration::from_millis(max_ms);
                while tokio::time::Instant::now() < max_deadline {
                    match tokio::time::timeout(quiet, output_rx.recv()).await {
                        Ok(Ok(chunk)) => collected.extend_from_slice(&chunk),
                        Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
                        Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => break,
                        Err(_) => break,
                    }
                }
                return (collected, code);
            }
            _ = tokio::time::sleep_until(deadline) => {
                return (collected, -1);
            }
        }
    }
}

async fn wait_for_output_contains(
    output_rx: &mut tokio::sync::broadcast::Receiver<Vec<u8>>,
    needle: &str,
    timeout_ms: u64,
) -> anyhow::Result<Vec<u8>> {
    let mut collected = Vec::new();
    let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_millis(timeout_ms);

    while tokio::time::Instant::now() < deadline {
        let now = tokio::time::Instant::now();
        let remaining = deadline.saturating_duration_since(now);
        match tokio::time::timeout(remaining, output_rx.recv()).await {
            Ok(Ok(chunk)) => {
                collected.extend_from_slice(&chunk);
                if String::from_utf8_lossy(&collected).contains(needle) {
                    return Ok(collected);
                }
            }
            Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
            Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => {
                anyhow::bail!(
                    "PTY output closed while waiting for {needle:?}: {:?}",
                    String::from_utf8_lossy(&collected)
                );
            }
            Err(_) => break,
        }
    }

    anyhow::bail!(
        "timed out waiting for {needle:?} in PTY output: {:?}",
        String::from_utf8_lossy(&collected)
    );
}

async fn wait_for_python_repl_ready(
    output_rx: &mut tokio::sync::broadcast::Receiver<Vec<u8>>,
    timeout_ms: u64,
    ready_marker: &str,
) -> anyhow::Result<Vec<u8>> {
    let mut collected = Vec::new();
    let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_millis(timeout_ms);

    while tokio::time::Instant::now() < deadline {
        let now = tokio::time::Instant::now();
        let remaining = deadline.saturating_duration_since(now);
        match tokio::time::timeout(remaining, output_rx.recv()).await {
            Ok(Ok(chunk)) => {
                collected.extend_from_slice(&chunk);
                if String::from_utf8_lossy(&collected).contains(ready_marker) {
                    return Ok(collected);
                }
            }
            Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
            Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => {
                anyhow::bail!(
                    "PTY output closed while waiting for Python REPL readiness: {:?}",
                    String::from_utf8_lossy(&collected)
                );
            }
            Err(_) => break,
        }
    }

    anyhow::bail!(
        "timed out waiting for Python REPL readiness marker {ready_marker:?} in PTY: {:?}",
        String::from_utf8_lossy(&collected)
    );
}

#[cfg(unix)]
async fn wait_for_python_repl_ready_via_probe(
    writer: &tokio::sync::mpsc::Sender<Vec<u8>>,
    output_rx: &mut tokio::sync::broadcast::Receiver<Vec<u8>>,
    timeout_ms: u64,
    newline: &str,
) -> anyhow::Result<Vec<u8>> {
    let mut collected = Vec::new();
    let marker = "__codex_pty_ready__";
    let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_millis(timeout_ms);
    let probe_window = tokio::time::Duration::from_millis(if cfg!(windows) { 750 } else { 250 });

    while tokio::time::Instant::now() < deadline {
        writer
            .send(format!("print('{marker}'){newline}").into_bytes())
            .await?;

        let probe_deadline = tokio::time::Instant::now() + probe_window;
        loop {
            let now = tokio::time::Instant::now();
            if now >= deadline || now >= probe_deadline {
                break;
            }
            let remaining = std::cmp::min(
                deadline.saturating_duration_since(now),
                probe_deadline.saturating_duration_since(now),
            );
            match tokio::time::timeout(remaining, output_rx.recv()).await {
                Ok(Ok(chunk)) => {
                    collected.extend_from_slice(&chunk);
                    if String::from_utf8_lossy(&collected).contains(marker) {
                        return Ok(collected);
                    }
                }
                Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
                Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => {
                    anyhow::bail!(
                        "PTY output closed while waiting for Python REPL readiness: {:?}",
                        String::from_utf8_lossy(&collected)
                    );
                }
                Err(_) => break,
            }
        }
    }

    anyhow::bail!(
        "timed out waiting for Python REPL readiness in PTY: {:?}",
        String::from_utf8_lossy(&collected)
    );
}

#[cfg(unix)]
fn process_exists(pid: i32) -> anyhow::Result<bool> {
    let result = unsafe { libc::kill(pid, 0) };
    if result == 0 {
        return Ok(true);
    }

    let err = std::io::Error::last_os_error();
    match err.raw_os_error() {
        Some(libc::ESRCH) => Ok(false),
        Some(libc::EPERM) => Ok(true),
        _ => Err(err.into()),
    }
}

#[cfg(unix)]
async fn wait_for_marker_pid(
    output_rx: &mut tokio::sync::broadcast::Receiver<Vec<u8>>,
    marker: &str,
    timeout_ms: u64,
) -> anyhow::Result<i32> {
    let mut collected = Vec::new();
    let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_millis(timeout_ms);
    loop {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            anyhow::bail!(
                "timed out waiting for marker {marker:?} in PTY output: {:?}",
                String::from_utf8_lossy(&collected)
            );
        }

        let remaining = deadline.saturating_duration_since(now);
        let chunk = tokio::time::timeout(remaining, output_rx.recv())
            .await
            .map_err(|_| anyhow::anyhow!("timeout waiting for PTY output"))??;
        collected.extend_from_slice(&chunk);

        let text = String::from_utf8_lossy(&collected);
        let mut offset = 0;
        while let Some(pos) = text[offset..].find(marker) {
            let marker_start = offset + pos;
            let suffix = &text[marker_start + marker.len()..];
            let digits_len = suffix
                .chars()
                .take_while(char::is_ascii_digit)
                .map(char::len_utf8)
                .sum::<usize>();
            if digits_len == 0 {
                offset = marker_start + marker.len();
                continue;
            }

            let pid_str = &suffix[..digits_len];
            let trailing = &suffix[digits_len..];
            if trailing.is_empty() {
                break;
            }
            return Ok(pid_str.parse()?);
        }
    }
}

#[cfg(unix)]
async fn wait_for_process_exit(pid: i32, timeout_ms: u64) -> anyhow::Result<bool> {
    let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_millis(timeout_ms);
    loop {
        if !process_exists(pid)? {
            return Ok(true);
        }
        if tokio::time::Instant::now() >= deadline {
            return Ok(false);
        }
        tokio::time::sleep(tokio::time::Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pty_python_repl_emits_output_and_exits() -> anyhow::Result<()> {
    let Some(python) = find_python() else {
        eprintln!("python not found; skipping pty_python_repl_emits_output_and_exits");
        return Ok(());
    };

    let ready_marker = "__codex_pty_ready__";
    let args = vec![
        "-i".to_string(),
        "-q".to_string(),
        "-c".to_string(),
        format!("print('{ready_marker}')"),
    ];
    let env_map: HashMap<String, String> = std::env::vars().collect();
    let spawned = spawn_pty_process(
        &python,
        &args,
        Path::new("."),
        &env_map,
        &None,
        TerminalSize::default(),
        crate::ChildFds::Inherited(&[]),
    )
    .await?;
    let (session, mut output_rx, exit_rx) = combine_spawned_output(spawned);
    let writer = session.writer_sender();
    let newline = if cfg!(windows) { "\r\n" } else { "\n" };
    let startup_timeout_ms = if cfg!(windows) { 10_000 } else { 5_000 };
    let mut output =
        wait_for_python_repl_ready(&mut output_rx, startup_timeout_ms, ready_marker).await?;
    writer
        .send(format!("print('hello from pty'){newline}").into_bytes())
        .await?;
    writer.send(format!("exit(){newline}").into_bytes()).await?;

    let timeout_ms = if cfg!(windows) { 10_000 } else { 5_000 };
    let (remaining_output, code) = collect_output_until_exit(output_rx, exit_rx, timeout_ms).await;
    output.extend_from_slice(&remaining_output);
    let text = String::from_utf8_lossy(&output);

    assert!(
        text.contains("hello from pty"),
        "expected python output in PTY: {text:?}"
    );
    assert_eq!(code, 0, "expected python to exit cleanly");

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pipe_process_round_trips_stdin() -> anyhow::Result<()> {
    let (program, args) = if cfg!(windows) {
        let cmd = std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".to_string());
        (
            cmd,
            vec![
                "/Q".to_string(),
                "/V:ON".to_string(),
                "/D".to_string(),
                "/C".to_string(),
                "set /p line= & echo(!line!".to_string(),
            ],
        )
    } else {
        let Some(python) = find_python() else {
            eprintln!("python not found; skipping pipe_process_round_trips_stdin");
            return Ok(());
        };
        (
            python,
            vec![
                "-u".to_string(),
                "-c".to_string(),
                "import sys; print(sys.stdin.readline().strip());".to_string(),
            ],
        )
    };
    let env_map: HashMap<String, String> = std::env::vars().collect();
    let spawned = spawn_pipe_process(&program, &args, Path::new("."), &env_map, &None, &[]).await?;
    let (session, output_rx, exit_rx) = combine_spawned_output(spawned);
    let writer = session.writer_sender();
    let newline = if cfg!(windows) { "\r\n" } else { "\n" };
    writer
        .send(format!("roundtrip{newline}").into_bytes())
        .await?;
    drop(writer);
    session.close_stdin();

    let (output, code) = collect_output_until_exit(output_rx, exit_rx, /*timeout_ms*/ 5_000).await;
    let text = String::from_utf8_lossy(&output);

    assert!(
        text.contains("roundtrip"),
        "expected pipe process to echo stdin: {text:?}"
    );
    assert_eq!(code, 0, "expected python -c to exit cleanly");

    Ok(())
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pipe_process_detaches_from_parent_session() -> anyhow::Result<()> {
    let parent_sid = unsafe { libc::getsid(0) };
    if parent_sid == -1 {
        anyhow::bail!("failed to read parent session id");
    }

    let env_map: HashMap<String, String> = std::env::vars().collect();
    let script = "echo $$; sleep 0.2";
    let (program, args) = shell_command(script);
    let spawned = spawn_pipe_process(&program, &args, Path::new("."), &env_map, &None, &[]).await?;

    let (_session, mut output_rx, exit_rx) = combine_spawned_output(spawned);
    let pid_bytes =
        tokio::time::timeout(tokio::time::Duration::from_millis(500), output_rx.recv()).await??;
    let pid_text = String::from_utf8_lossy(&pid_bytes);
    let child_pid: i32 = pid_text
        .split_whitespace()
        .next()
        .ok_or_else(|| anyhow::anyhow!("missing child pid output: {pid_text:?}"))?
        .parse()?;

    let child_sid = unsafe { libc::getsid(child_pid) };
    if child_sid == -1 {
        anyhow::bail!("failed to read child session id");
    }

    assert_eq!(child_sid, child_pid, "expected child to be session leader");
    assert_ne!(
        child_sid, parent_sid,
        "expected child to be detached from parent session"
    );

    let exit_code = exit_rx.await.unwrap_or(-1);
    assert_eq!(
        exit_code, 0,
        "expected detached pipe process to exit cleanly"
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pipe_and_pty_share_interface() -> anyhow::Result<()> {
    let env_map: HashMap<String, String> = std::env::vars().collect();

    let (pipe_program, pipe_args) = shell_command(&echo_sleep_command("pipe_ok"));
    let (pty_program, pty_args) = shell_command(&echo_sleep_command("pty_ok"));

    let pipe = spawn_pipe_process(
        &pipe_program,
        &pipe_args,
        Path::new("."),
        &env_map,
        &None,
        &[],
    )
    .await?;
    let pty = spawn_pty_process(
        &pty_program,
        &pty_args,
        Path::new("."),
        &env_map,
        &None,
        TerminalSize::default(),
        crate::ChildFds::Inherited(&[]),
    )
    .await?;
    let (pipe_session, pipe_output_rx, pipe_exit_rx) = combine_spawned_output(pipe);
    let (pty_session, pty_output_rx, pty_exit_rx) = combine_spawned_output(pty);

    let timeout_ms = if cfg!(windows) { 10_000 } else { 3_000 };
    let (pipe_out, pipe_code) =
        collect_output_until_exit(pipe_output_rx, pipe_exit_rx, timeout_ms).await;
    let (pty_out, pty_code) =
        collect_output_until_exit(pty_output_rx, pty_exit_rx, timeout_ms).await;

    for (session, code) in [(&pipe_session, pipe_code), (&pty_session, pty_code)] {
        assert_eq!(code, 0);
        assert!(session.has_exited());
        assert_eq!(session.exit_code(), Some(code));
    }
    assert!(
        String::from_utf8_lossy(&pipe_out).contains("pipe_ok"),
        "pipe output mismatch: {pipe_out:?}"
    );
    assert!(
        String::from_utf8_lossy(&pty_out).contains("pty_ok"),
        "pty output mismatch: {pty_out:?}"
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pipe_drains_stderr_without_stdout_activity() -> anyhow::Result<()> {
    let Some(python) = find_python() else {
        eprintln!("python not found; skipping pipe_drains_stderr_without_stdout_activity");
        return Ok(());
    };

    let script = "import sys\nchunk = 'E' * 65536\nfor _ in range(64):\n    sys.stderr.write(chunk)\n    sys.stderr.flush()\n";
    let args = vec!["-c".to_string(), script.to_string()];
    let env_map: HashMap<String, String> = std::env::vars().collect();
    let spawned = spawn_pipe_process(&python, &args, Path::new("."), &env_map, &None, &[]).await?;
    let (_session, output_rx, exit_rx) = combine_spawned_output(spawned);

    let (output, code) = collect_output_until_exit(output_rx, exit_rx, /*timeout_ms*/ 10_000).await;

    assert_eq!(code, 0, "expected python to exit cleanly");
    assert!(!output.is_empty(), "expected stderr output to be drained");

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pipe_process_can_expose_split_stdout_and_stderr() -> anyhow::Result<()> {
    let env_map: HashMap<String, String> = std::env::vars().collect();
    let (program, args) = shell_command(&split_stdout_stderr_command());
    let spawned =
        spawn_pipe_process_no_stdin(&program, &args, Path::new("."), &env_map, &None, &[]).await?;
    let SpawnedProcess {
        session: _session,
        stdout_rx,
        stderr_rx,
        exit_rx,
    } = spawned;

    let timeout_ms = if cfg!(windows) { 10_000 } else { 2_000 };
    let timeout = tokio::time::Duration::from_millis(timeout_ms);
    let stdout_task = tokio::spawn(async move { collect_split_output(stdout_rx).await });
    let stderr_task = tokio::spawn(async move { collect_split_output(stderr_rx).await });
    let code = tokio::time::timeout(timeout, exit_rx)
        .await
        .map_err(|_| anyhow::anyhow!("timed out waiting for split process exit"))?
        .unwrap_or(-1);
    let stdout = tokio::time::timeout(timeout, stdout_task)
        .await
        .map_err(|_| anyhow::anyhow!("timed out waiting to drain split stdout"))??;
    let stderr = tokio::time::timeout(timeout, stderr_task)
        .await
        .map_err(|_| anyhow::anyhow!("timed out waiting to drain split stderr"))??;

    let expected_stdout = if cfg!(windows) {
        b"split-out\r\n".to_vec()
    } else {
        b"split-out\n".to_vec()
    };
    let expected_stderr = if cfg!(windows) {
        b"split-err\r\n".to_vec()
    } else {
        b"split-err\n".to_vec()
    };

    assert_eq!(stdout, expected_stdout);
    assert_eq!(stderr, expected_stderr);
    assert_eq!(code, 0);

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn driver_backed_process_can_expose_split_stdout_and_stderr() -> anyhow::Result<()> {
    let (writer_tx, _writer_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(1);
    let (stdout_tx, stdout_driver_rx) = tokio::sync::broadcast::channel::<Vec<u8>>(8);
    let (stderr_tx, stderr_driver_rx) = tokio::sync::broadcast::channel::<Vec<u8>>(8);
    let (exit_tx, exit_rx) = tokio::sync::oneshot::channel::<i32>();

    let spawned = spawn_from_driver(ProcessDriver {
        writer_tx,
        stdout_rx: stdout_driver_rx,
        stderr_rx: Some(stderr_driver_rx),
        exit_rx,
        terminator: None,
        writer_handle: None,
        resizer: None,
        #[cfg(windows)]
        tty: false,
    });
    let error = spawned
        .session
        .signal(ProcessSignal::Interrupt)
        .expect_err("interrupting a driver without a terminator should remain unsupported");
    assert_eq!(error.kind(), std::io::ErrorKind::Unsupported);

    let SpawnedProcess {
        session: _session,
        stdout_rx,
        stderr_rx,
        exit_rx,
    } = spawned;
    let stdout_task = tokio::spawn(async move { collect_split_output(stdout_rx).await });
    let stderr_task = tokio::spawn(async move { collect_split_output(stderr_rx).await });

    stdout_tx.send(b"driver-out".to_vec())?;
    stderr_tx.send(b"driver-err".to_vec())?;
    drop(stdout_tx);
    drop(stderr_tx);
    exit_tx.send(0).expect("send exit code");

    let timeout = tokio::time::Duration::from_secs(2);
    let code = tokio::time::timeout(timeout, exit_rx)
        .await
        .map_err(|_| anyhow::anyhow!("timed out waiting for driver exit"))?
        .unwrap_or(-1);
    let stdout = tokio::time::timeout(timeout, stdout_task)
        .await
        .map_err(|_| anyhow::anyhow!("timed out waiting to drain driver stdout"))??;
    let stderr = tokio::time::timeout(timeout, stderr_task)
        .await
        .map_err(|_| anyhow::anyhow!("timed out waiting to drain driver stderr"))??;

    assert_eq!(stdout, b"driver-out".to_vec());
    assert_eq!(stderr, b"driver-err".to_vec());
    assert_eq!(code, 0);

    Ok(())
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn driver_backed_interrupt_terminates_once() {
    let terminations = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let callback_terminations = std::sync::Arc::clone(&terminations);
    let (writer_tx, _writer_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(1);
    let (_stdout_tx, stdout_rx) = tokio::sync::broadcast::channel::<Vec<u8>>(1);
    let (_exit_tx, exit_rx) = tokio::sync::oneshot::channel::<i32>();
    let spawned = spawn_from_driver(ProcessDriver {
        writer_tx,
        stdout_rx,
        stderr_rx: None,
        exit_rx,
        terminator: Some(Box::new(move || {
            callback_terminations.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        })),
        writer_handle: None,
        resizer: None,
        #[cfg(windows)]
        tty: false,
    });

    spawned
        .session
        .signal(ProcessSignal::Interrupt)
        .expect("interrupt should terminate the driver-backed process");
    drop(spawned.session);

    assert_eq!(terminations.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn driver_backed_process_can_resize_via_resizer_hook() -> anyhow::Result<()> {
    let (writer_tx, _writer_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(1);
    let (_stdout_tx, stdout_driver_rx) = tokio::sync::broadcast::channel::<Vec<u8>>(8);
    let (exit_tx, exit_rx) = tokio::sync::oneshot::channel::<i32>();
    let (size_tx, size_rx) = tokio::sync::oneshot::channel::<TerminalSize>();

    let size_tx = std::sync::Arc::new(std::sync::Mutex::new(Some(size_tx)));
    let spawned = spawn_from_driver(ProcessDriver {
        writer_tx,
        stdout_rx: stdout_driver_rx,
        stderr_rx: None,
        exit_rx,
        terminator: Some(Box::new(|| {})),
        writer_handle: None,
        resizer: Some(Box::new(move |size| {
            if let Ok(mut guard) = size_tx.lock()
                && let Some(size_tx) = guard.take()
            {
                let _ = size_tx.send(size);
            }
            Ok(())
        })),
        #[cfg(windows)]
        tty: true,
    });

    let error = spawned
        .session
        .signal(ProcessSignal::Interrupt)
        .expect_err("interrupting a PTY-backed driver should remain unsupported");
    assert_eq!(error.kind(), std::io::ErrorKind::Unsupported);

    spawned.session.resize(TerminalSize {
        rows: 40,
        cols: 120,
    })?;
    exit_tx.send(0).expect("send exit code");

    let resized = tokio::time::timeout(tokio::time::Duration::from_secs(2), size_rx)
        .await
        .map_err(|_| anyhow::anyhow!("timed out waiting for resize"))?
        .expect("receive resized terminal size");
    assert_eq!(
        resized,
        TerminalSize {
            rows: 40,
            cols: 120
        }
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn driver_backed_process_drains_output_that_arrives_after_exit_signal() -> anyhow::Result<()>
{
    let (writer_tx, _writer_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(1);
    let (stdout_tx, stdout_driver_rx) = tokio::sync::broadcast::channel::<Vec<u8>>(8);
    let (exit_tx, exit_rx) = tokio::sync::oneshot::channel::<i32>();

    let spawned = spawn_from_driver(ProcessDriver {
        writer_tx,
        stdout_rx: stdout_driver_rx,
        stderr_rx: None,
        exit_rx,
        terminator: None,
        writer_handle: None,
        resizer: None,
        #[cfg(windows)]
        tty: false,
    });

    let SpawnedProcess {
        session,
        stdout_rx,
        stderr_rx: _stderr_rx,
        exit_rx,
    } = spawned;
    let stdout_task = tokio::spawn(async move { collect_split_output(stdout_rx).await });

    assert_eq!((session.has_exited(), session.exit_code()), (false, None));
    exit_tx.send(17).expect("send exit code");
    let timeout = tokio::time::Duration::from_secs(2);
    let code = tokio::time::timeout(timeout, exit_rx)
        .await
        .map_err(|_| anyhow::anyhow!("timed out waiting for driver exit"))??;
    assert_eq!(code, 17);
    assert_eq!(
        (session.has_exited(), session.exit_code()),
        (true, Some(code))
    );

    stdout_tx.send(b"tail".to_vec())?;
    drop(stdout_tx);
    let stdout = tokio::time::timeout(timeout, stdout_task)
        .await
        .map_err(|_| anyhow::anyhow!("timed out waiting to drain driver stdout"))??;

    assert_eq!(stdout, b"tail".to_vec());

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pipe_terminate_aborts_detached_readers() -> anyhow::Result<()> {
    if !setsid_available() {
        eprintln!("setsid not available; skipping pipe_terminate_aborts_detached_readers");
        return Ok(());
    }

    let env_map: HashMap<String, String> = std::env::vars().collect();
    let script =
        "setsid sh -c 'i=0; while [ $i -lt 200 ]; do echo tick; sleep 0.01; i=$((i+1)); done' &";
    let (program, args) = shell_command(script);
    let spawned = spawn_pipe_process(&program, &args, Path::new("."), &env_map, &None, &[]).await?;
    let (session, mut output_rx, _exit_rx) = combine_spawned_output(spawned);

    let _ = tokio::time::timeout(tokio::time::Duration::from_millis(500), output_rx.recv())
        .await
        .map_err(|_| anyhow::anyhow!("expected detached output before terminate"))??;

    session.terminate();
    let mut post_rx = output_rx.resubscribe();

    let post_terminate =
        tokio::time::timeout(tokio::time::Duration::from_millis(200), post_rx.recv()).await;

    match post_terminate {
        Err(_) => Ok(()),
        Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => Ok(()),
        Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => {
            anyhow::bail!("unexpected output after terminate (lagged)")
        }
        Ok(Ok(chunk)) => anyhow::bail!(
            "unexpected output after terminate: {:?}",
            String::from_utf8_lossy(&chunk)
        ),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pipe_terminate_reaps_child() -> anyhow::Result<()> {
    let env_map: HashMap<String, String> = std::env::vars().collect();
    let command = if cfg!(windows) {
        "ping -n 60 127.0.0.1 > NUL"
    } else {
        "sleep 60"
    };
    let (program, args) = shell_command(command);
    let spawned = spawn_pipe_process(&program, &args, Path::new("."), &env_map, &None, &[]).await?;
    let (session, _output_rx, exit_rx) = combine_spawned_output(spawned);

    session.terminate();

    let exit_code = tokio::time::timeout(tokio::time::Duration::from_secs(5), exit_rx)
        .await
        .map_err(|_| anyhow::anyhow!("timed out waiting for terminated child to be reaped"))?
        .map_err(|_| anyhow::anyhow!("child waiter was aborted before reaping"))?;
    assert_eq!(session.exit_code(), Some(exit_code));
    assert!(session.has_exited());

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pipe_drop_reaps_child() -> anyhow::Result<()> {
    let env_map: HashMap<String, String> = std::env::vars().collect();
    let command = if cfg!(windows) {
        "ping -n 60 127.0.0.1 > NUL"
    } else {
        "sleep 60"
    };
    let (program, args) = shell_command(command);
    let spawned = spawn_pipe_process(&program, &args, Path::new("."), &env_map, &None, &[]).await?;
    let (session, _output_rx, exit_rx) = combine_spawned_output(spawned);

    drop(session);

    tokio::time::timeout(tokio::time::Duration::from_secs(5), exit_rx)
        .await
        .map_err(|_| anyhow::anyhow!("timed out waiting for dropped child to be reaped"))?
        .map_err(|_| anyhow::anyhow!("child waiter was aborted before reaping"))?;

    Ok(())
}

#[cfg(unix)]
enum PtyShutdown {
    Terminate,
    Drop,
}

#[cfg(unix)]
fn assert_pty_shutdown_with_detached_child(
    inherited_fds: &[i32],
    shutdown: PtyShutdown,
) -> anyhow::Result<()> {
    let Some(python) = find_python() else {
        eprintln!("python not found; skipping detached PTY shutdown test");
        return Ok(());
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let (session, child_pid) = runtime.block_on(async {
        let marker = "__codex_detached_pid:";
        // The detached child retains the slave descriptors but outlives the
        // original process group. Its alarm bounds a regressed runtime drop.
        let script = format!(
            r"import os, select, signal, time, tty
signal.alarm(10)
if os.fork() == 0:
    os.setsid()
    signal.signal(signal.SIGHUP, signal.SIG_IGN)
    signal.alarm(10)
    tty.setraw(0)
    print('{marker}' + str(os.getpid()), flush=True)
    select.select([0], [], [])
    print('__codex_input_ready__', flush=True)
    time.sleep(10)
    os._exit(0)
time.sleep(10)
"
        );
        let env_map: HashMap<String, String> = std::env::vars().collect();
        let spawned = spawn_pty_process(
            &python,
            &["-c".to_string(), script],
            Path::new("."),
            &env_map,
            &None,
            TerminalSize::default(),
            crate::ChildFds::Inherited(inherited_fds),
        )
        .await?;
        let (session, mut output_rx, exit_rx) = combine_spawned_output(spawned);
        let child_pid = wait_for_marker_pid(&mut output_rx, marker, /*timeout_ms*/ 2_000).await?;
        let writer = session.writer_sender();
        writer.send(vec![b'x'; 1024 * 1024]).await?;
        writer.send(b"pending".to_vec()).await?;
        // The slave reports readable input without consuming it; the first write
        // exceeds terminal capacity, so the second chunk must remain queued.
        wait_for_output_contains(
            &mut output_rx,
            "__codex_input_ready__",
            /*timeout_ms*/ 2_000,
        )
        .await?;
        assert_eq!(writer.capacity(), writer.max_capacity() - 1);
        drop(writer);
        let session = match shutdown {
            PtyShutdown::Terminate => {
                session.terminate();
                Some(session)
            }
            PtyShutdown::Drop => {
                drop(session);
                None
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(2), exit_rx).await??;
        Ok::<_, anyhow::Error>((session, child_pid))
    })?;

    let started = std::time::Instant::now();
    drop(runtime);
    let elapsed = started.elapsed();
    let detached_child_alive = process_exists(child_pid)?;
    let _ = unsafe { libc::kill(child_pid, libc::SIGKILL) };
    drop(session);
    assert!(
        elapsed < std::time::Duration::from_secs(2),
        "runtime shutdown waited for detached PTY child: {elapsed:?}"
    );
    assert!(
        detached_child_alive,
        "detached child exited before runtime shutdown"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn pty_spawn_without_io_driver_returns_error() -> anyhow::Result<()> {
    use std::os::fd::AsRawFd;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()?;
    let preserved_fd = std::fs::File::open("/dev/null")?;
    let env_map: HashMap<String, String> = std::env::vars().collect();
    let (program, args) = shell_command("true");
    for inherited_fds in [&[][..], &[preserved_fd.as_raw_fd()][..]] {
        let Err(error) = runtime.block_on(spawn_pty_process(
            &program,
            &args,
            Path::new("."),
            &env_map,
            &None,
            TerminalSize::default(),
            crate::ChildFds::Inherited(inherited_fds),
        )) else {
            anyhow::bail!("PTY spawn succeeded without a Tokio I/O driver");
        };
        assert_eq!(
            error.to_string(),
            "PTY I/O requires a Tokio runtime with I/O enabled"
        );
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn pty_terminate_allows_runtime_shutdown_with_detached_child() -> anyhow::Result<()> {
    assert_pty_shutdown_with_detached_child(&[], PtyShutdown::Terminate)
}

#[cfg(unix)]
#[test]
fn pty_drop_allows_runtime_shutdown_with_detached_child() -> anyhow::Result<()> {
    assert_pty_shutdown_with_detached_child(&[], PtyShutdown::Drop)
}

#[cfg(unix)]
#[test]
fn pty_preserving_fds_terminate_allows_runtime_shutdown_with_detached_child() -> anyhow::Result<()>
{
    use std::os::fd::AsRawFd;

    let preserved_fd = std::fs::File::open("/dev/null")?;
    assert_pty_shutdown_with_detached_child(&[preserved_fd.as_raw_fd()], PtyShutdown::Terminate)
}

#[cfg(unix)]
#[test]
fn pty_preserving_fds_drop_allows_runtime_shutdown_with_detached_child() -> anyhow::Result<()> {
    use std::os::fd::AsRawFd;

    let preserved_fd = std::fs::File::open("/dev/null")?;
    assert_pty_shutdown_with_detached_child(&[preserved_fd.as_raw_fd()], PtyShutdown::Drop)
}

#[cfg(unix)]
#[test]
fn pty_terminate_allows_runtime_shutdown_with_full_output_channel() -> anyhow::Result<()> {
    use std::os::fd::AsRawFd;

    let Some(python) = find_python() else {
        eprintln!("python not found; skipping PTY output backpressure test");
        return Ok(());
    };
    let preserved_fd = std::fs::File::open("/dev/null")?;
    for inherited_fds in [&[][..], &[preserved_fd.as_raw_fd()][..]] {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let (session, stdout_rx) = runtime.block_on(async {
            let env_map: HashMap<String, String> = std::env::vars().collect();
            let script =
                "import os, signal\nsignal.alarm(10)\nwhile True:\n    os.write(1, b'x' * 8192)\n";
            let SpawnedProcess {
                session,
                stdout_rx,
                exit_rx,
                ..
            } = spawn_pty_process(
                &python,
                &["-c".to_string(), script.to_string()],
                Path::new("."),
                &env_map,
                &None,
                TerminalSize::default(),
                crate::ChildFds::Inherited(inherited_fds),
            )
            .await?;
            tokio::time::timeout(std::time::Duration::from_secs(2), async {
                while stdout_rx.len() < stdout_rx.max_capacity() {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await?;
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            session.terminate();
            tokio::time::timeout(std::time::Duration::from_secs(2), exit_rx).await??;
            Ok::<_, anyhow::Error>((session, stdout_rx))
        })?;

        // Keep the receiver alive through runtime shutdown. An OS-thread
        // watchdog releases a regressed blocking_send without a Tokio timer.
        let (shutdown_tx, shutdown_rx) = std::sync::mpsc::channel();
        let receiver_guard = std::thread::spawn(move || {
            let _ = shutdown_rx.recv_timeout(std::time::Duration::from_secs(3));
            drop(stdout_rx);
        });
        let started = std::time::Instant::now();
        drop(runtime);
        let elapsed = started.elapsed();
        let _ = shutdown_tx.send(());
        receiver_guard
            .join()
            .map_err(|_| anyhow::anyhow!("output receiver watchdog panicked"))?;
        drop(session);
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "runtime shutdown waited on a full PTY output channel: {elapsed:?}"
        );
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pty_dropped_output_receiver_keeps_draining_child() -> anyhow::Result<()> {
    use std::os::fd::AsRawFd;

    let Some(python) = find_python() else {
        eprintln!("python not found; skipping PTY dropped output receiver test");
        return Ok(());
    };
    let preserved_fd = std::fs::File::open("/dev/null")?;
    let env_map: HashMap<String, String> = std::env::vars().collect();
    let script =
        "import signal, sys\nsignal.alarm(10)\nsys.stdout.buffer.write(b'x' * (4 * 1024 * 1024))";
    for inherited_fds in [&[][..], &[preserved_fd.as_raw_fd()][..]] {
        let SpawnedProcess {
            session: _session,
            stdout_rx,
            exit_rx,
            ..
        } = spawn_pty_process(
            &python,
            &["-c".to_string(), script.to_string()],
            Path::new("."),
            &env_map,
            &None,
            TerminalSize::default(),
            crate::ChildFds::Inherited(inherited_fds),
        )
        .await?;
        drop(stdout_rx);
        let code = tokio::time::timeout(std::time::Duration::from_secs(2), exit_rx).await??;
        assert_eq!(code, 0, "child should finish even when output is discarded");
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pty_close_stdin_preserves_large_input_and_delivers_eof() -> anyhow::Result<()> {
    let Some(python) = find_python() else {
        eprintln!("python not found; skipping PTY input backpressure and EOF test");
        return Ok(());
    };
    let script = r"import signal, sys, termios, time
signal.alarm(10)
attrs = termios.tcgetattr(0)
attrs[3] &= ~termios.ECHO
termios.tcsetattr(0, termios.TCSANOW, attrs)
print('__ready__', flush=True)
time.sleep(0.2)
data = sys.stdin.buffer.read()
# Closing the portable writer appends a newline before VEOF.
assert data == b'0123456789abcdefghijklmnopqrstuvwxyz\n' * 32768 + b'\n', len(data)
print('__complete__', flush=True)
";
    let env_map: HashMap<String, String> = std::env::vars().collect();
    use std::os::fd::AsRawFd;
    let reader = std::fs::File::open("/dev/null")?;
    for fds in [&[][..], &[reader.as_raw_fd()][..]] {
        let spawned = spawn_pty_process(
            &python,
            &["-c".to_string(), script.to_string()],
            Path::new("."),
            &env_map,
            &None,
            TerminalSize::default(),
            crate::ChildFds::Attached(fds),
        )
        .await?;
        let (session, mut output_rx, exit_rx) = combine_spawned_output(spawned);
        wait_for_output_contains(&mut output_rx, "__ready__", /*timeout_ms*/ 2_000).await?;
        let writer = session.writer_sender();
        writer
            .send(b"0123456789abcdefghijklmnopqrstuvwxyz\n".repeat(32_768))
            .await?;
        drop(writer);
        session.close_stdin();

        let (output, code) =
            collect_output_until_exit(output_rx, exit_rx, /*timeout_ms*/ 5_000).await;
        assert_eq!(
            (code, String::from_utf8_lossy(&output).trim()),
            (0, "__complete__")
        );
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn pty_terminate_reaps_child_when_waiter_is_queued() -> anyhow::Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()?;
    let (blocker_started_tx, blocker_started_rx) = std::sync::mpsc::channel();
    let (release_blocker_tx, release_blocker_rx) = std::sync::mpsc::channel();
    // Keep the PTY's blocking child waiter queued until after termination.
    runtime.spawn_blocking(move || {
        let _ = blocker_started_tx.send(());
        let _ = release_blocker_rx.recv_timeout(std::time::Duration::from_secs(5));
    });
    blocker_started_rx.recv_timeout(std::time::Duration::from_secs(2))?;

    let pid_file = std::env::temp_dir().join(format!(
        "codex-pty-reap-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos()
    ));
    runtime.block_on(async {
        let mut env_map: HashMap<String, String> = std::env::vars().collect();
        env_map.insert(
            "CODEX_PTY_TEST_PID_FILE".to_string(),
            pid_file.display().to_string(),
        );
        let (program, args) =
            shell_command("printf '%s' \"$$\" > \"$CODEX_PTY_TEST_PID_FILE\"; sleep 60");
        let spawned = spawn_pty_process(
            &program,
            &args,
            Path::new("."),
            &env_map,
            &None,
            TerminalSize::default(),
            crate::ChildFds::Inherited(&[]),
        )
        .await?;
        let (session, _output_rx, exit_rx) = combine_spawned_output(spawned);

        let child_pid = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if let Ok(pid) = std::fs::read_to_string(&pid_file)
                    && let Ok(pid) = pid.parse::<libc::pid_t>()
                {
                    return pid;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(|_| anyhow::anyhow!("timed out waiting for the PTY child PID"))?;
        std::fs::remove_file(&pid_file)?;

        session.terminate();
        drop(session);
        release_blocker_tx.send(())?;
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), exit_rx)
            .await
            .map_err(|_| anyhow::anyhow!("timed out waiting for the PTY child waiter"))?;

        // A returned PID proves an exited child was still an unreaped zombie.
        let wait_result = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let result =
                    unsafe { libc::waitpid(child_pid, std::ptr::null_mut(), libc::WNOHANG) };
                if result != 0 {
                    return result;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(|_| anyhow::anyhow!("timed out waiting for the PTY child to exit"))?;
        let wait_error = std::io::Error::last_os_error();
        assert_eq!(
            wait_result, -1,
            "PTY child {child_pid} remained an unreaped zombie"
        );
        assert_eq!(wait_error.raw_os_error(), Some(libc::ECHILD));

        Ok(())
    })
}

#[tokio::test]
async fn pty_rejects_invalid_working_directory() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let mut env: HashMap<_, _> = std::env::vars().collect();
    let home_key = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    env.insert(
        home_key.to_owned(),
        home.path().to_string_lossy().into_owned(),
    );
    let (program, args) = shell_command("exit 0");
    for dir in ["missing", ".\0suffix"] {
        let result = spawn_pty_process(
            &program,
            &args,
            &home.path().join(dir),
            &env,
            &None,
            TerminalSize::default(),
            crate::ChildFds::Inherited(&[]),
        )
        .await;
        assert!(result.is_err(), "PTY launched with invalid cwd {dir:?}");
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;

            let snapshot = std::fs::File::open("/dev/null")?;
            let result = spawn_pty_process(
                &program,
                &args,
                &home.path().join(dir),
                &env,
                &None,
                TerminalSize::default(),
                crate::ChildFds::Attached(&[snapshot.as_raw_fd()]),
            )
            .await;
            assert!(
                result.is_err(),
                "PTY with a snapshot launched with invalid cwd {dir:?}"
            );
        }
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn pty_with_dispatch_name_uses_child_cwd_and_path() -> anyhow::Result<()> {
    let cwd = tempfile::tempdir()?;
    std::fs::create_dir_all(cwd.path().join("bin/tools"))?;
    std::os::unix::fs::symlink("/bin/sh", cwd.path().join("bin/tools/sh"))?;
    let env = HashMap::new();
    let mut search_env = env.clone();
    search_env.insert("PATH".to_owned(), "bin".to_owned());
    let arg0 = Some("pty-dispatch".to_owned());
    let args = [
        "-c".to_owned(),
        r#"test -x bin/tools/sh && printf '%s' "$0""#.to_owned(),
    ];
    let spawn = |program, env| {
        spawn_pty_process(
            program,
            &args,
            cwd.path(),
            env,
            &arg0,
            TerminalSize::default(),
            crate::ChildFds::Inherited(&[]),
        )
    };
    assert!(
        spawn("sh", &env).await.is_err(),
        "PTY searched outside its environment"
    );
    for (program, env) in [("./bin/tools/sh", &env), ("tools/sh", &search_env)] {
        let mut child = spawn(program, env).await?;
        let mut output = Vec::new();
        while let Some(chunk) = child.stdout_rx.recv().await {
            output.extend(chunk);
        }
        assert_eq!(
            (child.exit_rx.await?, output),
            (0, b"pty-dispatch".to_vec())
        );
    }

    // A script can still find itself via $0 after changing directories.
    let script = cwd.path().join("script");
    codex_utils_cargo_bin::write_executable(&script, "#!/bin/sh\ncd / && test -f \"$0\"\n")?;
    let child = spawn("./script", &env).await?;
    assert_eq!(child.exit_rx.await?, 0);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn pty_attachments_preserve_shell_environment_and_signal_status() -> anyhow::Result<()> {
    use std::os::fd::AsRawFd;
    let reader = std::fs::File::open("/dev/null")?;
    let fds = [reader.as_raw_fd()];
    let flags = unsafe { libc::fcntl(reader.as_raw_fd(), libc::F_GETFD) };
    assert_eq!(flags & libc::FD_CLOEXEC, libc::FD_CLOEXEC);
    let mut output = Vec::new();
    for (fds, expected_status) in [
        (crate::ChildFds::Inherited(&[]), 1),
        (crate::ChildFds::Attached(&fds), 1),
        (crate::ChildFds::Inherited(&fds), 143),
    ] {
        let descriptor_check = fds
            .as_slice()
            .first()
            .map(|fd| format!("/bin/cat /dev/fd/{fd} >/dev/null || exit 42; "))
            .unwrap_or_default();
        let spawned = spawn_pty_process(
            "/bin/sh",
            &[
                "-c".to_string(),
                format!("{descriptor_check}/usr/bin/printenv SHELL; kill -TERM $$"),
            ],
            Path::new("/"),
            &HashMap::new(),
            &None,
            TerminalSize::default(),
            fds,
        )
        .await?;
        assert_eq!(
            unsafe { libc::fcntl(reader.as_raw_fd(), libc::F_GETFD) },
            flags
        );
        let (bytes, status) =
            tokio::join!(collect_split_output(spawned.stdout_rx), spawned.exit_rx);
        assert_eq!(status?, expected_status);
        output.push(bytes);
    }
    assert!(!output[0].is_empty());
    assert_eq!(output[0], output[1]);
    Ok(())
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pty_terminate_kills_background_children_in_same_process_group() -> anyhow::Result<()> {
    let env_map: HashMap<String, String> = std::env::vars().collect();
    let marker = "__codex_bg_pid:";
    let script = format!("sleep 1000 & bg=$!; echo {marker}$bg; wait");
    let (program, args) = shell_command(&script);
    let spawned = spawn_pty_process(
        &program,
        &args,
        Path::new("."),
        &env_map,
        &None,
        TerminalSize::default(),
        crate::ChildFds::Inherited(&[]),
    )
    .await?;
    let (session, mut output_rx, exit_rx) = combine_spawned_output(spawned);

    let bg_pid = match wait_for_marker_pid(&mut output_rx, marker, /*timeout_ms*/ 2_000).await {
        Ok(pid) => pid,
        Err(err) => {
            session.terminate();
            return Err(err);
        }
    };
    assert!(
        process_exists(bg_pid)?,
        "expected background child pid {bg_pid} to exist before terminate"
    );

    session.terminate();

    tokio::time::timeout(tokio::time::Duration::from_secs(3), exit_rx)
        .await
        .map_err(|_| anyhow::anyhow!("timed out waiting for terminated PTY child to be reaped"))?
        .map_err(|_| anyhow::anyhow!("PTY child waiter was aborted before reaping"))?;
    assert!(session.has_exited());

    let exited = wait_for_process_exit(bg_pid, /*timeout_ms*/ 3_000).await?;
    if !exited {
        let _ = unsafe { libc::kill(bg_pid, libc::SIGKILL) };
    }

    assert!(
        exited,
        "background child pid {bg_pid} survived PTY terminate()"
    );

    Ok(())
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pty_spawn_can_preserve_inherited_fds() -> anyhow::Result<()> {
    use std::io::Read;
    use std::os::fd::AsRawFd;
    use std::os::fd::FromRawFd;

    let mut fds = [0; 2];
    let result = unsafe { libc::pipe(fds.as_mut_ptr()) };
    if result != 0 {
        return Err(std::io::Error::last_os_error().into());
    }

    let mut read_end = unsafe { std::fs::File::from_raw_fd(fds[0]) };
    let write_end = unsafe { std::fs::File::from_raw_fd(fds[1]) };

    let mut env_map: HashMap<String, String> = std::env::vars().collect();
    env_map.insert(
        "PRESERVED_FD".to_string(),
        write_end.as_raw_fd().to_string(),
    );

    let script = "printf __preserved__ >\"/dev/fd/$PRESERVED_FD\"";
    let spawned = spawn_pty_process(
        "/bin/sh",
        &["-c".to_string(), script.to_string()],
        Path::new("."),
        &env_map,
        &None,
        TerminalSize::default(),
        crate::ChildFds::Inherited(&[write_end.as_raw_fd()]),
    )
    .await?;

    drop(write_end);

    let (_session, output_rx, exit_rx) = combine_spawned_output(spawned);
    let (_, code) = collect_output_until_exit(output_rx, exit_rx, /*timeout_ms*/ 2_000).await;
    assert_eq!(code, 0, "expected preserved-fd PTY child to exit cleanly");

    let mut pipe_output = String::new();
    read_end.read_to_string(&mut pipe_output)?;
    assert_eq!(pipe_output, "__preserved__");

    Ok(())
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pty_preserving_inherited_fds_keeps_python_repl_running() -> anyhow::Result<()> {
    use std::os::fd::AsRawFd;
    use std::os::fd::FromRawFd;

    let Some(python) = find_python() else {
        eprintln!(
            "python not found; skipping pty_preserving_inherited_fds_keeps_python_repl_running"
        );
        return Ok(());
    };

    let mut fds = [0; 2];
    let result = unsafe { libc::pipe(fds.as_mut_ptr()) };
    if result != 0 {
        return Err(std::io::Error::last_os_error().into());
    }

    let read_end = unsafe { std::fs::File::from_raw_fd(fds[0]) };
    let preserved_fd = unsafe { std::fs::File::from_raw_fd(fds[1]) };

    let mut env_map: HashMap<String, String> = std::env::vars().collect();
    env_map.insert(
        "PRESERVED_FD".to_string(),
        preserved_fd.as_raw_fd().to_string(),
    );

    let spawned = spawn_pty_process(
        &python,
        &[],
        Path::new("."),
        &env_map,
        &None,
        TerminalSize::default(),
        crate::ChildFds::Inherited(&[preserved_fd.as_raw_fd()]),
    )
    .await?;
    drop(read_end);
    drop(preserved_fd);

    let (session, mut output_rx, exit_rx) = combine_spawned_output(spawned);
    let writer = session.writer_sender();
    let newline = "\n";
    let mut output = wait_for_python_repl_ready_via_probe(
        &writer,
        &mut output_rx,
        /*timeout_ms*/ 5_000,
        newline,
    )
    .await?;
    let marker = "__codex_preserved_py_pid:";
    writer
        .send(format!("import os; print('{marker}' + str(os.getpid())){newline}").into_bytes())
        .await?;

    let python_pid = match wait_for_marker_pid(&mut output_rx, marker, /*timeout_ms*/ 2_000).await {
        Ok(pid) => pid,
        Err(err) => {
            session.terminate();
            return Err(err);
        }
    };
    assert!(
        process_exists(python_pid)?,
        "expected python pid {python_pid} to stay alive after prompt output"
    );

    writer.send(format!("exit(){newline}").into_bytes()).await?;
    let (remaining_output, code) =
        collect_output_until_exit(output_rx, exit_rx, /*timeout_ms*/ 5_000).await;
    output.extend_from_slice(&remaining_output);

    assert_eq!(code, 0, "expected python to exit cleanly");

    Ok(())
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pty_spawn_with_inherited_fds_reports_exec_failures() -> anyhow::Result<()> {
    use std::os::fd::AsRawFd;
    use std::os::fd::FromRawFd;

    let mut fds = [0; 2];
    let result = unsafe { libc::pipe(fds.as_mut_ptr()) };
    if result != 0 {
        return Err(std::io::Error::last_os_error().into());
    }

    let read_end = unsafe { std::fs::File::from_raw_fd(fds[0]) };
    let write_end = unsafe { std::fs::File::from_raw_fd(fds[1]) };

    let env_map: HashMap<String, String> = std::env::vars().collect();
    let spawn_result = spawn_pty_process(
        "/definitely/missing/command",
        &[],
        Path::new("."),
        &env_map,
        &None,
        TerminalSize::default(),
        crate::ChildFds::Inherited(&[write_end.as_raw_fd()]),
    )
    .await;

    drop(read_end);
    drop(write_end);

    let err = match spawn_result {
        Ok(spawned) => {
            spawned.session.terminate();
            anyhow::bail!("missing executable unexpectedly spawned");
        }
        Err(err) => err,
    };
    let err_text = err.to_string();
    assert!(
        err_text.contains("No such file")
            || err_text.contains("not found")
            || err_text.contains("os error 2"),
        "expected spawn error for missing executable, got: {err_text}",
    );

    Ok(())
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pty_spawn_with_inherited_fds_supports_resize() -> anyhow::Result<()> {
    use std::os::fd::AsRawFd;
    use std::os::fd::FromRawFd;

    let mut fds = [0; 2];
    let result = unsafe { libc::pipe(fds.as_mut_ptr()) };
    if result != 0 {
        return Err(std::io::Error::last_os_error().into());
    }

    let read_end = unsafe { std::fs::File::from_raw_fd(fds[0]) };
    let write_end = unsafe { std::fs::File::from_raw_fd(fds[1]) };

    let env_map: HashMap<String, String> = std::env::vars().collect();
    let script = "stty -echo; printf 'start:%s\\n' \"$(stty size)\"; IFS= read _line; printf 'after:%s\\n' \"$(stty size)\"";
    let spawned = spawn_pty_process(
        "/bin/sh",
        &["-c".to_string(), script.to_string()],
        Path::new("."),
        &env_map,
        &None,
        TerminalSize {
            rows: 31,
            cols: 101,
        },
        crate::ChildFds::Inherited(&[write_end.as_raw_fd()]),
    )
    .await?;

    let (session, mut output_rx, exit_rx) = combine_spawned_output(spawned);
    let writer = session.writer_sender();
    let mut output = wait_for_output_contains(
        &mut output_rx,
        "start:31 101\r\n",
        /*timeout_ms*/ 5_000,
    )
    .await?;

    session.resize(TerminalSize {
        rows: 45,
        cols: 132,
    })?;
    writer.send(b"go\n".to_vec()).await?;
    session.close_stdin();

    let (remaining_output, code) =
        collect_output_until_exit(output_rx, exit_rx, /*timeout_ms*/ 5_000).await;
    output.extend_from_slice(&remaining_output);
    let text = String::from_utf8_lossy(&output);
    let normalized = text.replace("\r\n", "\n");

    assert!(
        normalized.contains("after:45 132\n"),
        "expected resized PTY dimensions in output: {text:?}"
    );
    assert_eq!(code, 0, "expected shell to exit cleanly after resize");

    drop(read_end);
    drop(write_end);

    Ok(())
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pipe_spawn_no_stdin_can_preserve_inherited_fds() -> anyhow::Result<()> {
    use std::io::Read;
    use std::os::fd::AsRawFd;
    use std::os::fd::FromRawFd;

    let mut fds = [0; 2];
    let result = unsafe { libc::pipe(fds.as_mut_ptr()) };
    if result != 0 {
        return Err(std::io::Error::last_os_error().into());
    }

    let mut read_end = unsafe { std::fs::File::from_raw_fd(fds[0]) };
    let write_end = unsafe { std::fs::File::from_raw_fd(fds[1]) };

    let mut env_map: HashMap<String, String> = std::env::vars().collect();
    env_map.insert(
        "PRESERVED_FD".to_string(),
        write_end.as_raw_fd().to_string(),
    );

    let script = "printf __pipe_preserved__ >\"/dev/fd/$PRESERVED_FD\"";
    let spawned = spawn_pipe_process_no_stdin(
        "/bin/sh",
        &["-c".to_string(), script.to_string()],
        Path::new("."),
        &env_map,
        &None,
        &[write_end.as_raw_fd()],
    )
    .await?;

    drop(write_end);

    let (_session, output_rx, exit_rx) = combine_spawned_output(spawned);
    let (_, code) = collect_output_until_exit(output_rx, exit_rx, /*timeout_ms*/ 2_000).await;
    assert_eq!(code, 0, "expected preserved-fd pipe child to exit cleanly");

    let mut pipe_output = String::new();
    read_end.read_to_string(&mut pipe_output)?;
    assert_eq!(pipe_output, "__pipe_preserved__");

    Ok(())
}

#[cfg(target_os = "linux")]
#[path = "spawn_helper_tests.rs"]
pub(crate) mod spawn_helper_tests;
