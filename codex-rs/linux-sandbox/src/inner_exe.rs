//! Select the inner executable after procfs preflight, before running any workload.

use crate::bwrap::BwrapArgs;
use crate::bwrap::ProcAccess;
use rustix::fs::Mode;
use rustix::fs::OFlags;
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

/// Use the running executable if its fd will be reachable inside the mounts.
pub(crate) fn pin_if_visible(launch: &mut BwrapArgs) -> io::Result<bool> {
    if launch.proc_self_fd_access == ProcAccess::Hidden {
        return Ok(false);
    }
    let flags = OFlags::PATH | OFlags::CLOEXEC;
    let exe_fd = rustix::fs::open("/proc/self/exe", flags, Mode::empty())?;
    let exe = File::from(crate::proxy_lifecycle::move_fd_above_stdio(exe_fd)?);
    let fd = exe.as_raw_fd();
    let args = &mut launch.args;
    let separator = args
        .iter()
        .position(|arg| arg == "--")
        .ok_or_else(|| io::Error::other("missing inner command"))?;
    let fd_path = format!("/proc/self/fd/{fd}");
    let use_fd = match launch.proc_self_fd_access {
        ProcAccess::Fresh => true,
        ProcAccess::Hidden => false,
        // A bind carries host submounts and masks along with procfs.
        ProcAccess::Inherited => {
            matches!((Path::new(&fd_path).metadata(), exe.metadata()), (Ok(path), Ok(file))
            if (path.dev(), path.ino()) == (file.dev(), file.ino()))
        }
    };
    if use_fd {
        args[separator + 1] = fd_path;
        args.insert(separator + 2, format!("--inner-exe-fd={fd}"));
        launch.preserved_files.push(exe);
    }
    Ok(use_fd)
}
