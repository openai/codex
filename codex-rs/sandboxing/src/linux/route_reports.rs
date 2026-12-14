//! Forward inner-launch decisions from short-lived helpers to the executor's metrics client.

use std::io;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;

pub(super) fn open() -> io::Result<UnixStream> {
    let (sender, mut receiver) = UnixStream::pair()?;
    // A metrics attachment must never occupy a standard stream, even if the executor closed one.
    if sender.as_raw_fd() <= libc::STDERR_FILENO || receiver.as_raw_fd() <= libc::STDERR_FILENO {
        return Err(io::Error::other("standard descriptor unavailable"));
    }
    sender.set_nonblocking(true)?;
    std::thread::Builder::new()
        .name("sandbox-metrics".into())
        .spawn(move || {
            let mut buffer = [0; 256];
            loop {
                let n = match receiver.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                };
                if let Some(metrics) = codex_otel::global() {
                    for (marker, route, changed) in [
                        (b'F', "fd", "not_observed"),
                        (b'R', "fd", "observed"),
                        (b'P', "pathname", "not_observed"),
                    ] {
                        let count = buffer[..n].iter().filter(|&&byte| byte == marker).count();
                        if count > 0 {
                            let _ = metrics.counter(
                                "codex.linux_sandbox.inner_launch",
                                count as i64,
                                &[
                                    ("route", route),
                                    ("system_bwrap_install_path_change", changed),
                                ],
                            );
                        }
                    }
                    for (marker, access) in
                        [(b'W', "modifiable"), (b'S', "protected"), (b'U', "unknown")]
                    {
                        let count = buffer[..n].iter().filter(|&&byte| byte == marker).count();
                        if count > 0 {
                            let _ = metrics.counter(
                                "codex.linux_sandbox.system_bwrap_launch",
                                count as i64,
                                &[("host_access", access)],
                            );
                        }
                    }
                }
            }
        })?;
    Ok(sender)
}
