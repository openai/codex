use std::error::Error;

use tokio::io;
use tokio::io::AsyncBufReadExt;
use tokio::io::AsyncWriteExt;
use tokio::io::BufReader;

use crate::fs_helper::FsHelperOpenResponse;
use crate::fs_helper::FsHelperPayload;
use crate::fs_helper::FsHelperRequest;
use crate::fs_helper::FsHelperResponse;
use crate::fs_helper::map_fs_error;
use crate::fs_helper::run_direct_request;
use crate::regular_file;

pub fn main() -> ! {
    let exit_code = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => match runtime.block_on(serve(BufReader::new(io::stdin()), io::stdout())) {
            Ok(()) => 0,
            Err(err) => {
                eprintln!("fs sandbox helper failed: {err}");
                1
            }
        },
        Err(err) => {
            eprintln!("failed to start fs sandbox helper runtime: {err}");
            1
        }
    };
    std::process::exit(exit_code);
}

async fn serve(
    mut stdin: impl io::AsyncBufRead + Unpin,
    mut stdout: impl io::AsyncWrite + Unpin,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    #[cfg(target_os = "linux")]
    let mut mounts = None;
    loop {
        let mut input = String::new();
        if stdin.read_line(&mut input).await? == 0 {
            return Ok(());
        }
        #[cfg(target_os = "linux")]
        if let Some(checks) = input.strip_prefix('!') {
            mounts = Some(codex_linux_sandbox::VerifiedMounts::verify(
                checks.as_bytes(),
            )?);
            stdout.write_all(b"\n").await?;
            stdout.flush().await?;
            continue;
        }
        #[cfg(target_os = "linux")]
        if let Some(mounts) = &mounts {
            mounts.recheck()?;
        }
        // Older Unix executors send a single JSON request terminated by EOF.
        let request: FsHelperRequest = serde_json::from_str(&input)?;
        let reusable = input.ends_with('\n') && request.is_read_only();
        let mut opened_file = None;
        let result = match request {
            FsHelperRequest::Open(params) => {
                let result: io::Result<_> = async {
                    let path = params.path.to_abs_path()?;
                    let file = regular_file::open(path.as_path(), params.mode).await?;
                    // Unix can hand the opened fd directly to the parent.
                    #[cfg(unix)]
                    crate::sandboxed_file_open::transfer_file(&file)?;
                    let response = FsHelperOpenResponse {
                        // Windows duplicates from the helper process instead.
                        #[cfg(windows)]
                        process_id: std::process::id(),
                        // The parent needs the raw handle to duplicate it.
                        #[cfg(windows)]
                        file_handle: {
                            use std::os::windows::io::AsRawHandle;

                            file.as_raw_handle() as usize as u64
                        },
                    };
                    opened_file = Some(file);
                    Ok(FsHelperPayload::Open(response))
                }
                .await;
                result.map_err(map_fs_error)
            }
            request => run_direct_request(request).await,
        };
        let response = match result {
            Ok(payload) => FsHelperResponse::Ok(payload),
            Err(error) => FsHelperResponse::Error(error),
        };
        stdout
            .write_all(serde_json::to_string(&response)?.as_bytes())
            .await?;
        stdout.write_all(b"\n").await?;
        stdout.flush().await?;

        // Keep the Windows handle alive until the parent duplicates it.
        #[cfg(windows)]
        if opened_file.is_some() {
            use tokio::io::AsyncReadExt;

            let mut acknowledgement = Vec::new();
            stdin.read_to_end(&mut acknowledgement).await?;
        }
        drop(opened_file);
        if !reusable {
            return Ok(());
        }
    }
}

#[cfg(test)]
#[path = "fs_helper_main_tests.rs"]
mod tests;
