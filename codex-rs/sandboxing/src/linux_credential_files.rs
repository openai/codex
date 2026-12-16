//! Prepare credential files for a Linux helper launch. Check the source before
//! reading it here and again in the helper before projecting the masked file.

use super::WrappedSandboxCommand;
use crate::SandboxType;
use std::fs::File;
use std::fs::Metadata;
use std::io;
use std::io::Read as _;
use std::io::Write as _;
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::process::Command;
use std::process::ExitStatus;
use std::process::Stdio;

use anyhow::Context as _;
use anyhow::Result;
use anyhow::ensure;
use codex_network_proxy::CredentialFileExtraction;
use codex_network_proxy::NetworkProxy;
use codex_network_proxy::PROXY_ENV_KEYS;
use codex_protocol::permissions::FileSystemAccessMode;
use codex_protocol::permissions::FileSystemSandboxPolicy;
use codex_protocol::permissions::ReadDenyMatcher;
use rustix::fs::MemfdFlags;
use rustix::fs::OFlags;
use rustix::fs::SealFlags;
use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;
use tokio::net::unix::pipe::Receiver;
use tokio::process::Child;

const MAX_FILE_BYTES: u64 = 1024 * 1024;

/// One file selected by the caller's credential policy.
pub struct CredentialFile<'a> {
    pub path: &'a str,
    pub extraction: CredentialFileExtraction<'a>,
    pub url_prefixes: &'a [String],
}

pub fn path_allowed(
    path: &Path,
    policy: &FileSystemSandboxPolicy,
    cwd: &Path,
    denied: Option<&ReadDenyMatcher>,
) -> io::Result<bool> {
    Ok(path.is_absolute()
        && !path.starts_with("/proc")
        && !path.starts_with("/dev")
        && path.canonicalize()?.as_os_str() == path.as_os_str()
        && policy.resolve_access_for_local_path_with_cwd(path, cwd) == FileSystemAccessMode::Read
        && !path
            .ancestors()
            .any(|ancestor| policy.can_write_local_path_with_cwd(ancestor, cwd))
        && !denied.is_some_and(|matcher| matcher.is_local_path_read_denied(path)))
}

pub fn valid_source(metadata: &Metadata) -> bool {
    metadata.is_file() && metadata.nlink() == 1
}

fn sealed_file(bytes: &[u8]) -> Result<File> {
    let mut file = File::from(rustix::fs::memfd_create(
        "codex-sandbox",
        MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING,
    )?);
    file.write_all(bytes)?;
    rustix::fs::fcntl_add_seals(
        &file,
        SealFlags::WRITE | SealFlags::GROW | SealFlags::SHRINK | SealFlags::SEAL,
    )?;
    Ok(File::open(format!("/proc/self/fd/{}", file.as_raw_fd()))?)
}

/// Only regular-file redirects need a relay. Terminals, pipes and /dev/null
/// retain their original behavior, including terminal job control.
pub struct Launch {
    proxy: NetworkProxy,
    input: Option<File>,
    output: Option<Receiver>,
}

impl Launch {
    pub async fn wait(self, child: &mut Child) -> io::Result<ExitStatus> {
        // Child::wait closes stdin unless we take it first.
        let stdin = child.stdin.take();
        let stderr = child.stderr.take();
        let input = async move {
            if let (Some(file), Some(mut pipe)) = (self.input, stdin)
                && let Err(error) =
                    tokio::io::copy(&mut tokio::fs::File::from_std(file), &mut pipe).await
                && error.kind() != io::ErrorKind::BrokenPipe
            {
                return Err(error);
            }
            Ok(())
        };
        let wait = async {
            let status = child.wait().await;
            self.proxy.revoke_credential_files();
            status
        };
        let (status, (), (), ()) = tokio::try_join!(
            wait,
            input,
            forward_output(self.output, tokio::io::stdout()),
            forward_output(stderr, tokio::io::stderr()),
        )?;
        Ok(status)
    }
}

async fn forward_output(
    pipe: Option<impl AsyncRead + Unpin>,
    mut destination: impl AsyncWrite + Unpin,
) -> io::Result<()> {
    if let Some(mut pipe) = pipe {
        tokio::io::copy(&mut pipe, &mut destination).await?;
    }
    Ok(())
}

fn same_file(a: &Metadata, b: &Metadata) -> bool {
    (a.dev(), a.ino()) == (b.dev(), b.ino())
}

/// Check all configured paths before launch diagnostics can reach stderr.
pub fn stderr_matches<'a>(mut paths: impl Iterator<Item = &'a str>) -> io::Result<bool> {
    let stderr = std::fs::metadata("/proc/self/fd/2")?;
    Ok(stderr.is_file()
        && paths
            .any(|path| std::fs::metadata(path).is_ok_and(|source| same_file(&stderr, &source))))
}

/// Returns `None` if the pinned source aliases stderr. In that case the caller
/// must stop without emitting a diagnostic into the credential.
pub async fn prepare<'a>(
    mut wrapped: WrappedSandboxCommand,
    rules: impl ExactSizeIterator<Item = CredentialFile<'a>>,
) -> Result<Option<(Command, Launch)>> {
    let request = &mut wrapped.request;
    ensure!(
        request.sandbox == SandboxType::LinuxSeccomp && request.arg0.is_some(),
        "missing Linux helper"
    );
    ensure!(rules.len() <= 64, "too many credential files");
    let proxy = request
        .network
        .take()
        .context("credential files require a managed network proxy")?;
    let mut args = Vec::new();
    let stderr = std::fs::metadata("/proc/self/fd/2")?;
    // The sandbox must never inherit a regular file that it could reopen via /proc.
    let stdin = std::fs::metadata("/proc/self/fd/0")?;
    let stdout = std::fs::metadata("/proc/self/fd/1")?;
    let mut input = None;
    let policy = request.permission_profile.file_system_sandbox_policy();
    let cwd = request.sandbox_policy_cwd.to_abs_path()?;
    let denied =
        ReadDenyMatcher::try_new_for_local_paths(&policy, &cwd).map_err(std::io::Error::other)?;
    let mut files = Vec::new();
    for rule in rules {
        ensure!(
            !rule.url_prefixes.is_empty(),
            "credential files require an HTTPS destination"
        );
        let path = Path::new(rule.path);
        ensure!(
            path_allowed(path, &policy, &cwd, denied.as_ref())?,
            "credential file requires a canonical read-only path"
        );
        // Pin without opening devices or following a symlink swapped in after the policy check.
        let source = File::from(rustix::fs::openat2(
            rustix::fs::CWD,
            path,
            OFlags::PATH | OFlags::CLOEXEC,
            rustix::fs::Mode::empty(),
            rustix::fs::ResolveFlags::NO_SYMLINKS,
        )?);
        let meta = source.metadata()?;
        ensure!(valid_source(&meta), "invalid credential source");
        if same_file(&stderr, &meta) {
            return Ok(None);
        }
        ensure!(
            !same_file(&meta, &stdout),
            "cannot redirect output to a credential file"
        );
        let mut bytes = Vec::new();
        File::open(format!("/proc/self/fd/{}", source.as_raw_fd()))?
            .take(MAX_FILE_BYTES + 1)
            .read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() as u64 <= MAX_FILE_BYTES,
            "credential file exceeds size limit"
        );
        let masked = proxy
            .prepare_credential_file(&bytes, rule.extraction, rule.url_prefixes)
            .await?
            .context("credential file extraction selected no bytes")?;
        let replacement = sealed_file(&masked)?;
        if same_file(&stdin, &meta) {
            // The shell may have opened the same file through an alias before launch.
            input = Some(replacement.try_clone()?);
        }
        args.extend([
            "--credential-file-path".to_owned(),
            rule.path.to_owned(),
            "--credential-file-source-fd".to_owned(),
            source.as_raw_fd().to_string(),
            "--credential-file-masked-fd".to_owned(),
            replacement.as_raw_fd().to_string(),
        ]);
        files.extend([source, replacement]);
    }

    // Only proxy routing belongs in the helper environment. Restore the
    // command's remaining environment after filesystem isolation.
    let mut env = std::mem::take(&mut request.env);
    request
        .env
        .insert("PATH".to_owned(), "/usr/bin:/bin".to_owned());
    for &key in PROXY_ENV_KEYS {
        if let Some(value) = env.remove(key) {
            request.env.insert(key.to_owned(), value);
        }
    }
    let carrier = sealed_file(&serde_json::to_vec(&env)?)?;
    args.push("--credential-file-command-env-fd".to_owned());
    args.push(carrier.as_raw_fd().to_string());
    files.push(carrier);
    request.command.splice(1..1, args);
    let mut command = wrapped.into_direct_command()?;
    let mut output = None;
    if stdout.is_file() {
        let (reader, writer) = io::pipe()?;
        // A shared log (e.g. >log 2>&1) must have one pipe to preserve write order.
        if same_file(&stdout, &stderr) {
            command.stderr(writer.try_clone()?);
        }
        command.stdout(writer);
        output = Some(Receiver::from_owned_fd(reader.into())?);
    }
    if stderr.is_file() && !same_file(&stdout, &stderr) {
        command.stderr(Stdio::piped());
    }

    if stdin.is_file() {
        // A file opened before rotation can still be linked under a backup name.
        ensure!(
            input.is_some(),
            "file masking only allows regular-file stdin from a configured credential file"
        );
        command.stdin(Stdio::piped());
    }

    // SAFETY: Only async-signal-safe fcntl runs in the forked child. The command
    // owns the files until spawn and the parent's copies stay close-on-exec.
    unsafe {
        command.pre_exec(move || {
            for file in &files {
                rustix::io::fcntl_setfd(file, rustix::io::FdFlags::empty())?;
            }
            Ok(())
        });
    }
    Ok(Some((
        command,
        Launch {
            proxy,
            input,
            output,
        },
    )))
}
