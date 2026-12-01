//! Read raw PNG output using the caller's deadline for every PowerShell candidate.
//! Reap the helper on cancellation, including when its children inherit stdout.

use super::PasteImageError;
use std::process::Stdio;
use std::time::Instant;
use tokio::io::AsyncReadExt;
use tokio_util::sync::CancellationToken;

pub(super) async fn read_command(
    mut command: tokio::process::Command,
    deadline: Instant,
    cancel: &CancellationToken,
    limit: u64,
) -> Result<Option<Vec<u8>>, PasteImageError> {
    if Instant::now() >= deadline {
        return Err(PasteImageError::TimedOut);
    }
    if cancel.is_cancelled() {
        return Err(PasteImageError::Cancelled);
    }
    let mut child = command
        .process_group(/*pgroup*/ 0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(/*kill_on_drop*/ true)
        .spawn()?;
    let read = async {
        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| std::io::Error::other("missing clipboard pipe"))?;
        let mut png = Vec::new();
        (&mut stdout).take(limit).read_to_end(&mut png).await?;
        if png.len() as u64 == limit && stdout.read(&mut [0]).await? > 0 {
            return Err(PasteImageError::IoError(format!(
                "image exceeds the {limit}-byte input limit"
            )));
        }
        Ok(child.wait().await?.success().then_some(png))
    };
    let result = tokio::select! {
        biased;
        () = cancel.cancelled() => Err(PasteImageError::Cancelled),
        () = tokio::time::sleep_until(deadline.into()) => Err(PasteImageError::TimedOut),
        result = read => result,
    };
    if result.is_err() {
        crate::command_output::stop_wsl_helper(&mut child).await?;
    }
    result
}

#[cfg(test)]
#[path = "wsl_image_tests.rs"]
mod tests;
