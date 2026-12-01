#![cfg(test)]

use super::*;
use pretty_assertions::assert_eq;
use std::time::Duration;

#[tokio::test]
async fn interrupted_reads_reap_the_provider() {
    let dir = tempfile::tempdir().unwrap();
    for cause in [PasteImageError::TimedOut, PasteImageError::Cancelled] {
        let path = dir.path().join(cause.to_string());
        let cancel = CancellationToken::new();
        let mut command = tokio::process::Command::new("/bin/sh");
        command
            .args(["-c", r#"echo $$ > "$1"; exec sleep 30"#, "provider"])
            .arg(&path);
        let deadline = Instant::now() + Duration::from_secs(/*secs*/ 2);
        let observe = async {
            loop {
                if let Ok(text) = std::fs::read_to_string(&path)
                    && let Ok(pid) = text.trim().parse::<u32>()
                {
                    if matches!(cause, PasteImageError::Cancelled) {
                        cancel.cancel();
                    }
                    break pid;
                }
                tokio::task::yield_now().await;
            }
        };
        let (result, pid) = tokio::join!(
            read_command(command, deadline, &cancel, /*limit*/ 1024),
            observe
        );
        assert_eq!(result.unwrap_err().to_string(), cause.to_string());
        assert!(!std::path::Path::new(&format!("/proc/{pid}")).exists());
    }
}

#[tokio::test]
async fn binary_output_is_complete_or_rejected_at_the_limit() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let bytes = (0..=255_u8).cycle().take(16 * 1024).collect::<Vec<_>>();
    std::fs::write(file.path(), &bytes).unwrap();
    let read = async |limit| {
        let mut command = tokio::process::Command::new("cat");
        command.arg(file.path());
        let deadline = Instant::now() + Duration::from_secs(/*secs*/ 5);
        read_command(command, deadline, &CancellationToken::new(), limit).await
    };
    let size = bytes.len() as u64;
    assert_eq!(read(size).await.unwrap(), Some(bytes));
    assert!(matches!(
        read(size - 1).await,
        Err(PasteImageError::IoError(_))
    ));
}
