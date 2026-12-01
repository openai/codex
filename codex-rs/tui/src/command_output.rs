//! Capture short subprocess output without waiting on a pipe held open by descendants.

use std::io::Read;
use std::io::Seek;
use std::process::Command;
use std::time::Duration;
use std::time::Instant;

/// Use a native shell so a stalled Windows executable launch happens in the child.
#[cfg(any(target_os = "linux", all(test, unix)))]
pub(crate) fn wsl_command(executable: &std::path::Path) -> tokio::process::Command {
    let mut command =
        tokio::process::Command::from(codex_utils_process::background_command("/bin/sh"));
    command
        .args(["-c", r#"exec "$@""#, "codex-wsl-clipboard"])
        .arg(executable);
    command
}

/// Stop a clipboard helper launched with process_group(0), including adapter children.
#[cfg(any(target_os = "linux", all(test, unix)))]
pub(crate) async fn stop_wsl_helper(child: &mut tokio::process::Child) -> std::io::Result<()> {
    if let Some(pid) = child.id() {
        // SAFETY: process_group(0) assigned the owned, unreaped child its own group.
        unsafe { libc::killpg(pid as libc::pid_t, libc::SIGKILL) };
    }
    let _ = child.start_kill();
    // wait() closes stdin. Hold the writer's pipe open so EOF cannot publish partial input.
    let _stdin = child.stdin.take();
    child.wait().await?;
    Ok(())
}

const POLL_INTERVAL: Duration = Duration::from_millis(/*millis*/ 10);
const MAX_OUTPUT_BYTES: u64 = 4096;

pub(crate) fn command_stdout_before_deadline(
    command: &mut Command,
    deadline: Instant,
) -> Option<Vec<u8>> {
    if Instant::now() >= deadline {
        return None;
    }
    let mut stdout = tempfile::tempfile().ok()?;
    command.stdout(stdout.try_clone().ok()?);
    let mut child = command.spawn().ok()?;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return None;
                }
                stdout.rewind().ok()?;
                let mut output = Vec::new();
                stdout
                    .take(MAX_OUTPUT_BYTES)
                    .read_to_end(&mut output)
                    .ok()?;
                return Some(output);
            }
            Ok(None) if !remaining.is_zero() => {
                std::thread::sleep(remaining.min(POLL_INTERVAL));
            }
            Ok(None) | Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}
