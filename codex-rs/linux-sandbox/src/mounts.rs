//! Ordered Linux mount operations. Sources stay open through planning and
//! verification. Only the launcher renders descriptor numbers into argv.

use crate::bwrap::BwrapArgs;
use crate::proxy_lifecycle::move_fd_above_stdio;
use serde::Serialize;
use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::io::Seek;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Debug, Serialize)]
pub(crate) enum Source {
    Path(PathBuf),
    // Helper snapshots compare file identities separately. Descriptor numbers
    // have no meaning in another process.
    Fd(#[serde(skip)] Arc<File>),
}

#[derive(Debug, Serialize)]
pub(crate) enum Op {
    Read(Source),
    Write(Source),
    SharedMemory,
    FileMask,
    EmptyFile,
    /// Open the backing file at render time, after the supervisors fork.
    ReadOnlyBytes(&'static [u8]),
    Data(#[serde(skip)] File, u32),
    Tmpfs(Option<u32>),
    Dir(Option<u32>),
    RemountReadOnly,
    Symlink(String),
    Dev,
    Proc,
}

#[derive(Debug, Serialize)]
pub(crate) struct Mount {
    pub dest: PathBuf,
    pub op: Op,
}

impl Op {
    pub(crate) fn mode(&self) -> Option<u32> {
        match *self {
            Op::Tmpfs(mode) | Op::Dir(mode) => mode,
            Op::Data(_, mode) => Some(mode),
            Op::ReadOnlyBytes(_) => Some(0o444),
            Op::FileMask => Some(0),
            _ => None,
        }
    }

    pub fn at(self, dest: impl Into<PathBuf>) -> Mount {
        Mount {
            dest: dest.into(),
            op: self,
        }
    }
}

impl BwrapArgs {
    /// Render only after credential and resolver overlays are in place.
    pub(crate) fn render_argv(mut self, fd_binds: bool) -> io::Result<(Vec<OsString>, Vec<File>)> {
        let mut args: Vec<OsString> = Vec::new();
        let mut verify = Vec::new();
        for Mount { dest, op } in self.mounts {
            if !dest.is_absolute() {
                return Err(io::Error::other("relative sandbox mount destination"));
            }
            let writable = matches!(op, Op::Write(_));
            if let Some(mode) = op.mode() {
                args.extend(["--perms".into(), format!("{mode:03o}").into()]);
            }
            match op {
                Op::Read(source) | Op::Write(source) => {
                    let mut flag = if writable { "--bind" } else { "--ro-bind" }.to_owned();
                    let src = match source {
                        Source::Path(path) => path.into_os_string(),
                        Source::Fd(file) => {
                            // Bubblewrap consumes one FD per bind. Move the
                            // original on last use and duplicate only shared binds.
                            let file = match Arc::try_unwrap(file) {
                                Ok(file) => file,
                                Err(shared) => shared.try_clone()?,
                            };
                            let fd = file.as_raw_fd();
                            if fd <= libc::STDERR_FILENO {
                                return Err(io::Error::other("invalid sandbox mount descriptor"));
                            }
                            self.preserved_files.push(file);
                            if fd_binds {
                                flag.push_str("-fd");
                                fd.to_string().into()
                            } else {
                                let mut marker = OsString::from(format!("{fd}:"));
                                marker.push(&dest);
                                verify.extend(["--verify-fd-mount".into(), marker]);
                                format!("/proc/self/fd/{fd}").into()
                            }
                        }
                    };
                    args.extend([flag.into(), src]);
                }
                Op::SharedMemory => args.extend(["--bind-try".into(), "/dev/shm".into()]),
                Op::ReadOnlyBytes(_) | Op::Data(..) | Op::FileMask | Op::EmptyFile => {
                    let file = match op {
                        Op::Data(file, _) => file,
                        Op::ReadOnlyBytes(bytes) => {
                            let fd = rustix::fs::memfd_create(
                                "codex-overlay",
                                rustix::fs::MemfdFlags::CLOEXEC,
                            )?;
                            let mut file = File::from(move_fd_above_stdio(fd)?);
                            file.write_all(bytes)?;
                            file.rewind()?;
                            file
                        }
                        _ => File::open("/dev/null")?,
                    };
                    args.extend(["--ro-bind-data".into(), file.as_raw_fd().to_string().into()]);
                    self.preserved_files.push(file);
                }
                Op::Tmpfs(_) => args.push("--tmpfs".into()),
                Op::Dir(_) => args.push("--dir".into()),
                Op::RemountReadOnly => args.push("--remount-ro".into()),
                Op::Symlink(link) => args.extend(["--symlink".into(), link.into()]),
                Op::Dev => args.push("--dev".into()),
                Op::Proc => args.push("--proc".into()),
            }
            args.push(dest.into_os_string());
        }
        let mut argv: Vec<OsString> = self.args.into_iter().map(OsString::from).collect();
        if !verify.is_empty() {
            crate::launcher::insert_mount_verification(&mut argv, verify)
                .map_err(io::Error::other)?;
        }
        let prefix = argv.iter().position(|arg| arg == "--die-with-parent");
        let pos = prefix.map_or(0, |i| i + 1);
        argv.splice(pos..pos, args);
        Ok((argv, self.preserved_files))
    }
}
