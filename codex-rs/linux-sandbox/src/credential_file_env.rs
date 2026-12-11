//! Carries the ordinary child environment across the trusted loader and sandbox setup.
//! Only the sandboxed child applies these values, after the managed proxy endpoints are rewritten.

use codex_network_proxy::PROXY_ATTRIBUTION_TOKEN_ENV_KEY;
use codex_network_proxy::PROXY_ENV_KEYS;
use rustix::fs::SealFlags;
use std::collections::HashMap;
use std::fs::File;
use std::io;
use std::os::fd::FromRawFd;
use std::os::fd::RawFd;
use std::os::unix::fs::FileExt as _;
use std::os::unix::process::CommandExt as _;
use std::process::Command;

const MAX_ENVIRONMENT_BYTES: u64 = 2 * 1024 * 1024;

pub(crate) fn claim(fd: RawFd) -> io::Result<File> {
    if fd <= libc::STDERR_FILENO {
        return Err(io::Error::other("invalid command environment descriptor"));
    }
    // SAFETY: verify this inherited number before taking ownership; exec discarded its Rust owner.
    if unsafe { libc::fcntl(fd, libc::F_GETFD) } == -1 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the trusted executor supplies one distinct carrier per launch.
    let file = unsafe { File::from_raw_fd(fd) };
    let required = SealFlags::WRITE | SealFlags::GROW | SealFlags::SHRINK | SealFlags::SEAL;
    if !rustix::fs::fcntl_get_seals(&file)?.contains(required) {
        return Err(io::Error::other("unsealed command environment"));
    }
    rustix::io::fcntl_setfd(&file, rustix::io::FdFlags::CLOEXEC)?;
    Ok(file)
}

pub(crate) fn read(file: File) -> io::Result<HashMap<String, String>> {
    let len = file.metadata()?.len();
    if len > MAX_ENVIRONMENT_BYTES {
        return Err(io::Error::other(
            "protected command environment exceeds limit",
        ));
    }
    let mut bytes = vec![0; len as usize];
    file.read_exact_at(&mut bytes, 0)?;
    let env: HashMap<String, String> = serde_json::from_slice(&bytes)
        .map_err(|_| io::Error::other("invalid protected command environment"))?;
    if env.iter().any(|(key, value)| {
        key.is_empty()
            || key.contains(['=', '\0'])
            || value.contains('\0')
            || PROXY_ENV_KEYS.contains(&key.as_str())
    }) {
        return Err(io::Error::other(
            "invalid protected command environment entry",
        ));
    }
    Ok(env)
}

pub(crate) fn exec(command: Vec<String>, env: HashMap<String, String>) -> ! {
    // Carry the post-netns proxy environment. The host-side attribution token has already
    // been consumed by the trusted bridge and must never be restored from the command map.
    let error = Command::new(&command[0])
        .args(&command[1..])
        .env_clear()
        .envs(env)
        .envs(std::env::vars().filter(|(key, _)| {
            key != PROXY_ATTRIBUTION_TOKEN_ENV_KEY && PROXY_ENV_KEYS.contains(&key.as_str())
        }))
        .exec();
    panic!("failed to execute protected command: {error}");
}

#[cfg(test)]
#[path = "credential_file_env_tests.rs"]
mod tests;
